//! Wayland (GNOME/KDE): Portal RemoteDesktop + ScreenCast + PipeWire.
//!
//! Why this exists: on Wayland, apps cannot read the screen directly or inject mouse/keyboard
//! events into other windows. `xcap` calls the screenshot API for every frame
//! (shutter sound), and `enigo` delivers X11 events only to XWayland windows:
//! the real desktop cannot be controlled. Here the desktop is asked ONCE
//! ("remote control + screen sharing") and the permission is remembered with a persistent token;
//! video flows silently from PipeWire and input goes through the portal to the real desktop.
//!
//! Without the RemoteDesktop portal (e.g. wlroots) only ScreenCast is tried; input then
//! falls back to enigo. On GNOME mutter's own interfaces are used instead of the portal, with no
//! dialog at all ([`mutter`]). Linux only.

mod mutter;

use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ashpd::desktop::{
    remote_desktop::{Axis, DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions},
    screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
    PersistMode,
};
use pipewire as pw;
use pw::{properties::properties, spa};
use remote_friend_common::{InputEvent, MouseButton};

use crate::convert::{PixFmt, RawFrame};

/// Latest frame + generation counter. Multiple consumers (H.264, JPEG) share the same frame.
struct Latest {
    gen: u64,
    frame: Option<Arc<RawFrame>>,
}
static LATEST: Mutex<Latest> = Mutex::new(Latest { gen: 0, frame: None });
static NEW_FRAME: Condvar = Condvar::new();

/// Are PipeWire frames flowing?
static READY: AtomicBool = AtomicBool::new(false);
/// Is a portal round in progress? (the permission dialog may be open)
static STARTING: AtomicBool = AtomicBool::new(false);
/// Is portal input ready? (RemoteDesktop session open)
static INPUT_READY: AtomicBool = AtomicBool::new(false);
static INPUT_TX: Mutex<Option<tokio::sync::mpsc::Sender<InputEvent>>> = Mutex::new(None);
/// Logical size of the portal stream (mouse coordinates are given in this space).
static LOGICAL_W: AtomicI64 = AtomicI64::new(0);
static LOGICAL_H: AtomicI64 = AtomicI64::new(0);
/// Last PipeWire frame size (physical pixels).
static FRAME_W: AtomicU32 = AtomicU32::new(0);
static FRAME_H: AtomicU32 = AtomicU32::new(0);

/// The pointer is drawn into the picture (only when the desktop can't leave it out).
static CURSOR_EMBEDDED: AtomicBool = AtomicBool::new(true);

pub fn cursor_embedded() -> bool {
    CURSOR_EMBEDDED.load(Ordering::Relaxed)
}

/// The computer's pointer is part of the picture, so viewers see where it is (also when the
/// person at the computer moves it). Hidden only where the desktop can't draw it.
async fn cursor_mode(sc: &Screencast) -> CursorMode {
    let modes = sc.available_cursor_modes().await.unwrap_or_default();
    let mode = if modes.contains(CursorMode::Embedded) || !modes.contains(CursorMode::Hidden) {
        CursorMode::Embedded
    } else {
        CursorMode::Hidden
    };
    CURSOR_EMBEDDED.store(mode == CursorMode::Embedded, Ordering::Relaxed);
    mode
}

/// Screens granted by the portal (several if the user selected more than one): PipeWire
/// node id and logical size. The viewers see one of them; switching needs no new dialog.
static SCREENS: Mutex<Vec<(u32, (i32, i32))>> = Mutex::new(Vec::new());
/// Where each granted screen is on the desktop (logical, same order as SCREENS).
static SCREEN_POS: Mutex<Vec<(i32, i32)>> = Mutex::new(Vec::new());
/// The screen to show (PipeWire node). The PipeWire thread follows it: it closes the stream of
/// the previous screen and opens one for this one, on the same connection.
static ACTIVE_NODE: AtomicU32 = AtomicU32::new(0);
/// Index of the screen viewers chose last; a new portal session starts on it again.
static WANT_INDEX: AtomicUsize = AtomicUsize::new(0);
/// Bumped for every portal session: the PipeWire thread and the input task of an older session
/// stop and leave the shared state to the new one.
static SESSION_GEN: AtomicU64 = AtomicU64::new(0);
/// Earliest time (ms since process start) for the next portal session.
static NEXT_ATTEMPT_MS: AtomicU64 = AtomicU64::new(0);
/// Portal sessions in a row whose picture stopped before any frame arrived; spaces out new tries.
static FAILS: AtomicU32 = AtomicU32::new(0);
/// A portal session whose objects are still open (closing takes a moment after it ends).
static OPEN_SESSIONS: AtomicUsize = AtomicUsize::new(0);
/// The session the desktop closed (its "stop sharing" button, or it ended the session itself).
static CLOSED_GEN: AtomicU64 = AtomicU64::new(0);
/// The desktop stopped the sharing: the viewers were sent away; it starts again for the next
/// viewer that connects, not behind anyone's back.
static DESKTOP_STOPPED: AtomicBool = AtomicBool::new(false);

/// Logical sizes of the granted screens.
pub fn screens() -> Vec<(u32, u32)> {
    SCREENS
        .lock()
        .map(|l| l.iter().map(|(_, (w, h))| (*w.max(&0) as u32, *h.max(&0) as u32)).collect())
        .unwrap_or_default()
}

/// Logical positions of the granted screens (0, 0 where the desktop doesn't say).
pub fn screen_positions() -> Vec<(i32, i32)> {
    SCREEN_POS.lock().map(|l| l.clone()).unwrap_or_default()
}

/// Index of the screen being shared (on GNOME also while nobody watches: the one shown next).
pub fn active_screen() -> usize {
    let node = ACTIVE_NODE.load(Ordering::Relaxed);
    let shown = SCREENS.lock().ok().and_then(|l| l.iter().position(|(n, _)| *n == node));
    match shown {
        Some(i) => i,
        None if mutter::active() => WANT_INDEX.load(Ordering::Relaxed),
        None => 0,
    }
}

/// GNOME: every screen of the desktop, known without a session (Index, position, size, main).
/// None elsewhere: there only the screens the portal granted are known.
pub fn desktop_screens() -> Option<Vec<(i32, i32, u32, u32, bool)>> {
    if !mutter::active() {
        return None;
    }
    Some(mutter::layout().iter().map(|s| (s.x, s.y, s.w.max(0) as u32, s.h.max(0) as u32, s.primary)).collect())
}

/// Share another granted screen. The PipeWire thread moves its stream over within 100 ms.
/// On GNOME a screen can also be chosen while nobody watches: it is the one shown next.
pub fn select_screen(index: usize) -> bool {
    if !PW_ALIVE.load(Ordering::Relaxed) {
        if mutter::active() && index < mutter::layout().len() {
            WANT_INDEX.store(index, Ordering::Relaxed);
            return true;
        }
        return false;
    }
    let Some((node, _)) = SCREENS.lock().ok().and_then(|l| l.get(index).copied()) else { return false };
    WANT_INDEX.store(index, Ordering::Relaxed);
    ACTIVE_NODE.store(node, Ordering::Relaxed);
    true
}

/// Remember the granted screens and start sharing the one the viewers chose last.
/// Returns the node shown and the session's generation.
fn start_streams(streams: &[ashpd::desktop::screencast::Stream], fd: OwnedFd) -> anyhow::Result<(u32, u64)> {
    let list: Vec<(u32, (i32, i32))> =
        streams.iter().map(|s| (s.pipe_wire_node_id(), s.size().unwrap_or((0, 0)))).collect();
    let positions = streams.iter().map(|s| s.position().unwrap_or((0, 0))).collect();
    start_screens(list, positions, fd)
}

fn start_screens(list: Vec<(u32, (i32, i32))>, positions: Vec<(i32, i32)>, fd: OwnedFd) -> anyhow::Result<(u32, u64)> {
    if list.is_empty() {
        anyhow::bail!("portal returned no screen stream (nothing selected?)");
    }
    if list.len() > 1 {
        tracing::info!("portal granted {} screens", list.len());
    }
    let index = WANT_INDEX.load(Ordering::Relaxed).min(list.len() - 1);
    let node = list[index].0;
    // From here on an older session's threads and tasks stand down.
    let gen = SESSION_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    *SCREENS.lock().unwrap_or_else(|e| e.into_inner()) = list;
    *SCREEN_POS.lock().unwrap_or_else(|e| e.into_inner()) = positions;
    ACTIVE_NODE.store(node, Ordering::Relaxed);
    spawn_pw_thread(fd, gen)?;
    Ok((node, gen))
}

/// Logical size of a granted screen (pointer positions are given in it).
fn set_logical_size(node: u32) {
    let size = SCREENS.lock().ok().and_then(|l| l.iter().find(|(n, _)| *n == node).map(|(_, s)| *s));
    if let Some((w, h)) = size.filter(|(w, h)| *w > 0 && *h > 0) {
        LOGICAL_W.store(w as i64, Ordering::Relaxed);
        LOGICAL_H.store(h as i64, Ordering::Relaxed);
    }
}

fn now_ms() -> u64 {
    process_start().elapsed().as_millis() as u64
}

/// No new portal session before `delay` from now.
fn retry_in(delay: Duration) {
    NEXT_ATTEMPT_MS.store(now_ms() + delay.as_millis() as u64, Ordering::Relaxed);
}

/// Portal tasks run on tokio; calls may also come from the video thread.
static RUNTIME: std::sync::OnceLock<tokio::runtime::Handle> = std::sync::OnceLock::new();

/// Call once from main().
pub fn init_runtime(handle: tokio::runtime::Handle) {
    let _ = RUNTIME.set(handle);
}

fn process_start() -> Instant {
    static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *T0.get_or_init(Instant::now)
}

/// Is this Wayland? (On Xorg/Windows/macOS, xcap + enigo are enough.)
pub fn is_wayland() -> bool {
    let t = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
    let d = std::env::var("WAYLAND_DISPLAY").unwrap_or_default();
    t.eq_ignore_ascii_case("wayland") || !d.is_empty()
}

/// At the app's start: on GNOME nothing needs asking (sharing starts when a viewer connects);
/// elsewhere the portal asks now, while the computer's user is there to answer.
pub fn startup() {
    let Some(rt) = RUNTIME.get().cloned() else { return };
    if !is_wayland() {
        return;
    }
    rt.spawn(async {
        if !mutter::detect().await {
            ensure_started();
        }
    });
}

/// Start the portal session (from a tokio runtime). Does nothing if it is already open or opening.
/// After the desktop refused, it retries no sooner than 30 s later (when a viewer is waiting);
/// after the picture merely stopped, within seconds (the saved permission asks nobody).
pub fn ensure_started() {
    // The test pattern needs no screen: never open the desktop's sharing dialog for it.
    let test_pattern = std::env::var("RF_TEST_PATTERN").is_ok_and(|v| v == "1");
    if !is_wayland() || test_pattern || READY.load(Ordering::Relaxed) {
        return;
    }
    if now_ms() < NEXT_ATTEMPT_MS.load(Ordering::Relaxed) || DESKTOP_STOPPED.load(Ordering::Relaxed) {
        return;
    }
    // The previous session is still closing: the desktop would be asked for two at once.
    if !PW_ALIVE.load(Ordering::Relaxed) && OPEN_SESSIONS.load(Ordering::Relaxed) > 0 {
        return;
    }
    let Some(rt) = tokio::runtime::Handle::try_current().ok().or_else(|| RUNTIME.get().cloned()) else {
        tracing::warn!("wayland: no tokio runtime; cannot start the portal");
        return;
    };
    if STARTING.swap(true, Ordering::AcqRel) {
        return;
    }
    let gnome = mutter::active();
    if gnome {
        retry_in(Duration::from_secs(2));
    } else {
        // A pending or refused permission dialog is not asked for again within 30 s.
        retry_in(Duration::from_secs(30));
        tracing::info!("wayland: opening portal session (the desktop asks for permission the first time)");
        crate::status::update(|s| s.screen = crate::status::ScreenState::WaitingPermission);
        crate::status::notice(
            "Screen sharing: if your desktop asks for permission, turn ON 'Allow Remote Interaction' and click Share (asked once).",
        );
    }
    rt.spawn(async move {
        let result = portal_task().await;
        STARTING.store(false, Ordering::Release);
        if let Err(e) = result {
            if mutter::active() {
                // Tried again 2, 4, 8, 16, then every 30 s while a viewer waits; told once.
                let fails = FAILS.fetch_add(1, Ordering::Relaxed);
                retry_in(Duration::from_secs(2 << fails.min(4)).min(Duration::from_secs(30)));
                tracing::warn!("GNOME screen sharing failed ({}): {e:#}", fails + 1);
                if fails == 0 {
                    crate::status::notice(format!("Screen sharing could not start: {e:#}"));
                }
            } else {
                tracing::warn!("wayland portal failed: {e:#}");
                crate::status::update(|s| s.screen = crate::status::ScreenState::Denied);
                crate::status::notice(format!("Screen sharing permission was not granted: {e:#}"));
            }
        }
    });
}

/// A viewer connects: sharing that the desktop stopped may start again for it.
pub fn viewer_connected() {
    if DESKTOP_STOPPED.swap(false, Ordering::Relaxed) {
        NEXT_ATTEMPT_MS.store(0, Ordering::Relaxed);
    }
    ensure_started();
}

/// Ask again right away (desktop app button), ignoring the retry back-off.
/// Returns false when a session is still running (e.g. shared without remote control):
/// the saved permission is discarded and the app must restart to ask again.
pub fn retry() -> bool {
    let _ = std::fs::remove_file(token_path("rd_restore_token"));
    if PW_ALIVE.load(Ordering::Relaxed) {
        return false;
    }
    NEXT_ATTEMPT_MS.store(0, Ordering::Relaxed);
    DESKTOP_STOPPED.store(false, Ordering::Relaxed);
    ensure_started();
    true
}

/// True while the portal is still in its permission round or the first frame is pending.
pub fn portal_pending() -> bool {
    is_wayland()
        && !READY.load(Ordering::Relaxed)
        && (STARTING.load(Ordering::Relaxed) || PW_ALIVE.load(Ordering::Relaxed))
}

/// Is the PipeWire stream ready?
pub fn is_ready() -> bool {
    READY.load(Ordering::Relaxed)
}

/// Waits at most `timeout` for a frame newer than `last_gen`.
pub fn wait_frame(last_gen: &mut u64, timeout: Duration) -> Option<Arc<RawFrame>> {
    let deadline = Instant::now() + timeout;
    let mut g = LATEST.lock().ok()?;
    loop {
        if g.gen != *last_gen {
            if let Some(f) = g.frame.clone() {
                *last_gen = g.gen;
                return Some(f);
            }
        }
        let now = Instant::now();
        // Sleep until the deadline even while waiting for permission/the first frame (so an idle loop doesn't burn CPU).
        if now >= deadline {
            return None;
        }
        g = NEW_FRAME.wait_timeout(g, deadline - now).ok()?.0;
    }
}

/// Is portal input available?
pub fn input_ready() -> bool {
    INPUT_READY.load(Ordering::Relaxed)
}

/// Forward input to the portal task. Mouse moves are dropped when the queue is full.
pub fn send_input(ev: InputEvent) -> bool {
    let tx = INPUT_TX.lock().ok().and_then(|g| g.clone());
    match tx {
        Some(tx) => match tx.try_send(ev) {
            Ok(()) => true,
            Err(tokio::sync::mpsc::error::TrySendError::Full(InputEvent::MouseMove { .. })) => true,
            Err(_) => false,
        },
        None => false,
    }
}

fn token_path(name: &str) -> std::path::PathBuf {
    remote_friend_common::identity::config_dir().join(name)
}

fn load_token(name: &str) -> Option<String> {
    std::fs::read_to_string(token_path(name))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn save_token(name: &str, t: &str) {
    if let Err(e) = remote_friend_common::identity::write_private(&token_path(name), t.as_bytes()) {
        tracing::warn!("failed to write portal restore token: {e}");
    }
}

/// The portal tells apps apart by the systemd unit they run in: GNOME starts RemoteFriends in
/// "app-gnome-remotefriend-<pid>.scope", which the portal reads as the app "remotefriend", and
/// lets only that app use a permission saved under that name. GNOME moves a just-started app
/// into its unit some 50 ms after starting it, so a request made at once was filed under "no
/// app" and a later one under "remotefriend": a saved permission then belonged to the other
/// name half the time and the desktop asked again with its dialog, which nobody clicks when
/// the viewer is away. The first request therefore waits until the app is in its own unit, at
/// most 2 s after the start (a program started from a terminal never gets one).
async fn wait_for_app_unit() {
    static DONE: AtomicBool = AtomicBool::new(false);
    if DONE.swap(true, Ordering::Relaxed) {
        return;
    }
    let deadline = process_start() + Duration::from_secs(2);
    loop {
        let unit = own_unit();
        if unit.as_deref().is_some_and(|u| u.starts_with("app-")) || Instant::now() >= deadline {
            tracing::info!("portal: this app runs in {}", unit.as_deref().unwrap_or("an unknown unit"));
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// The systemd unit this process runs in, e.g. "app-gnome-remotefriend-1234.scope".
fn own_unit() -> Option<String> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = cgroup.lines().find_map(|l| l.strip_prefix("0::"))?;
    path.rsplit('/').next().filter(|u| !u.is_empty()).map(str::to_string)
}

async fn portal_task() -> anyhow::Result<()> {
    if mutter::detect().await && mutter::active() {
        match mutter::session().await {
            Ok(()) => return Ok(()),
            Err(e) if mutter::refused(&e) => {
                tracing::warn!("GNOME refused its remote desktop interface ({e:#}); using the portal");
                mutter::give_up();
                crate::status::update(|s| s.screen = crate::status::ScreenState::WaitingPermission);
            }
            Err(e) => return Err(e),
        }
    }
    wait_for_app_unit().await;
    if std::env::var("RF_NO_REMOTE_DESKTOP").map(|v| v == "1").unwrap_or(false) {
        return screencast_only().await;
    }
    match remote_desktop_session().await {
        Ok(()) => Ok(()),
        Err(e) => {
            tracing::warn!("RemoteDesktop portal unavailable ({e:#}); trying screen sharing only");
            screencast_only().await
        }
    }
}

/// Video + input in a single session. The input queue is processed for the lifetime of the session.
async fn remote_desktop_session() -> anyhow::Result<()> {
    let rd = RemoteDesktop::new().await?;
    let sc = Screencast::new().await?;
    let session = rd.create_session(Default::default()).await?;
    let token = load_token("rd_restore_token");
    rd.select_devices(
        &session,
        SelectDevicesOptions::default()
            .set_devices(DeviceType::Keyboard | DeviceType::Pointer)
            .set_persist_mode(PersistMode::ExplicitlyRevoked)
            .set_restore_token(token.as_deref()),
    )
    .await?;
    let cursor = cursor_mode(&sc).await;
    sc.select_sources(
        &session,
        SelectSourcesOptions::default()
            .set_cursor_mode(cursor)
            .set_sources(ashpd::enumflags2::BitFlags::from(SourceType::Monitor))
            // Several screens may be picked; the app switches between them without asking again.
            .set_multiple(true),
    )
    .await?;
    let response = rd.start(&session, None, Default::default()).await?.response()?;
    let devices = response.devices();
    let mut input_ok = devices.contains(DeviceType::Pointer) || devices.contains(DeviceType::Keyboard);
    if !input_ok {
        // Some desktops don't list the granted devices in the response. A (0,0) relative motion
        // doesn't move the cursor; if the portal accepts it, control is permitted.
        input_ok = rd.notify_pointer_motion(&session, 0.0, 0.0, Default::default()).await.is_ok();
        tracing::info!("portal device list empty; input probe: {}", if input_ok { "allowed" } else { "not allowed" });
    }
    // Kept also when mouse and keyboard were not allowed: otherwise every start asks again.
    // "Ask again" in the app discards it to ask for control.
    match response.restore_token() {
        Some(t) => save_token("rd_restore_token", t),
        None => {
            let _ = std::fs::remove_file(token_path("rd_restore_token"));
        }
    }
    let fd: OwnedFd = sc.open_pipe_wire_remote(&session, Default::default()).await?;
    let open = OpenSession::new();
    let (node_id, gen) = start_streams(response.streams(), fd)?;
    tracing::info!(
        "portal permission OK (remote control + screen, node {node_id}, {} screen(s), devices {:?})",
        response.streams().len(),
        response.devices()
    );
    crate::video::screens_changed();
    if !input_ok {
        crate::status::update(|s| s.screen = crate::status::ScreenState::NoInput);
        crate::status::notice(
            "Screen is shared but REMOTE CONTROL was not allowed (mouse/keyboard won't work). Click 'Ask again' and turn ON 'Allow Remote Interaction'.",
        );
        tracing::warn!("RemoteDesktop: no input device permission ({devices:?})");
        // The session must still stay alive for video.
        tokio::spawn(async move {
            hold_session(&session, gen).await;
            drop(rd);
            drop(open);
        });
        return Ok(());
    }
    crate::status::update(|s| s.screen = crate::status::ScreenState::Ready);
    crate::status::notice("Screen sharing and remote control are ready.");

    let (tx, rx) = tokio::sync::mpsc::channel::<InputEvent>(4096);
    *INPUT_TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
    INPUT_READY.store(true, Ordering::Release);
    // The session objects live in the input task; the task ends when the stream ends.
    tokio::spawn(input_loop(rd, session, rx, gen, open));
    Ok(())
}

/// Counts a portal session from the moment it shares until it is closed.
struct OpenSession;

impl OpenSession {
    fn new() -> Self {
        OPEN_SESSIONS.fetch_add(1, Ordering::AcqRel);
        OpenSession
    }
}

impl Drop for OpenSession {
    fn drop(&mut self) {
        OPEN_SESSIONS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Is session `gen` still the one being shared?
fn session_current(gen: u64) -> bool {
    SESSION_GEN.load(Ordering::Acquire) == gen && PW_ALIVE.load(Ordering::Relaxed)
}

/// Close a portal session; a desktop that doesn't answer is not waited for.
async fn close_session<T: ashpd::desktop::SessionPortal>(session: &ashpd::desktop::Session<T>) {
    let _ = tokio::time::timeout(Duration::from_secs(3), session.close()).await;
}

/// Keeps a portal session open while it is the one being shared, then closes it. When the desktop
/// closes it first, the PipeWire thread is told: its stream would only pause, never end.
async fn hold_session<T: ashpd::desktop::SessionPortal>(session: &ashpd::desktop::Session<T>, gen: u64) {
    let closed = closed_signal(session, gen);
    tokio::pin!(closed);
    while session_current(gen) {
        tokio::select! {
            _ = &mut closed => {}
            _ = tokio::time::sleep(Duration::from_millis(250)) => {}
        }
    }
    close_session(session).await;
}

/// Waits for the desktop to close the session, then marks it closed (never returns before).
async fn closed_signal<T: ashpd::desktop::SessionPortal>(session: &ashpd::desktop::Session<T>, gen: u64) {
    use futures_util::StreamExt;
    if let Ok(stream) = session.receive_closed().await {
        tokio::pin!(stream);
        if stream.next().await.is_some() && SESSION_GEN.load(Ordering::Acquire) == gen {
            tracing::info!("the desktop closed the screen sharing session");
            CLOSED_GEN.store(gen, Ordering::Release);
        }
    }
    std::future::pending::<()>().await
}

async fn input_loop(
    rd: RemoteDesktop,
    session: ashpd::desktop::Session<RemoteDesktop>,
    mut rx: tokio::sync::mpsc::Receiver<InputEvent>,
    gen: u64,
    open: OpenSession,
) {
    let mut errors = 0u32;
    let mut alive = tokio::time::interval(Duration::from_millis(250));
    let closed = closed_signal(&session, gen);
    tokio::pin!(closed);
    loop {
        tokio::select! {
            _ = &mut closed => {}
            ev = rx.recv() => {
                // None: a newer session took the input queue over.
                let Some(ev) = ev else { break };
                // Absolute pointer positions refer to the screen being shared.
                let node_id = ACTIVE_NODE.load(Ordering::Relaxed);
                if let Err(e) = inject(&rd, &session, node_id, ev).await {
                    errors += 1;
                    if errors <= 3 || errors % 100 == 0 {
                        tracing::warn!("portal input error ({errors}): {e}");
                    }
                }
            }
            _ = alive.tick() => {
                if !session_current(gen) {
                    break;
                }
            }
        }
    }
    // A newer session's input queue is not this one's to take away.
    if SESSION_GEN.load(Ordering::Acquire) == gen {
        INPUT_READY.store(false, Ordering::Release);
        *INPUT_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    close_session(&session).await;
    drop(open);
}

/// Legacy path: screen sharing only (input is left to enigo).
async fn screencast_only() -> anyhow::Result<()> {
    let proxy = Screencast::new().await?;
    let session = proxy.create_session(Default::default()).await?;
    let saved = load_token("pw_restore_token");
    let cursor = cursor_mode(&proxy).await;
    proxy
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_cursor_mode(cursor)
                .set_sources(ashpd::enumflags2::BitFlags::from(SourceType::Monitor))
                .set_multiple(true)
                .set_restore_token(saved.as_deref())
                .set_persist_mode(PersistMode::ExplicitlyRevoked),
        )
        .await?;
    let response = proxy.start(&session, None, Default::default()).await?.response()?;
    if let Some(t) = response.restore_token() {
        save_token("pw_restore_token", t);
    }
    let fd: OwnedFd = proxy.open_pipe_wire_remote(&session, Default::default()).await?;
    tracing::warn!("screen sharing only: mouse/keyboard may not reach non-XWayland windows");
    let open = OpenSession::new();
    let (_, gen) = start_streams(response.streams(), fd)?;
    crate::video::screens_changed();
    // If the session object is dropped the portal closes the stream: keep it alive until the stream ends.
    tokio::spawn(async move {
        hold_session(&session, gen).await;
        drop(open);
    });
    Ok(())
}

/// Is the PipeWire thread running? (session objects are kept alive while it is)
static PW_ALIVE: AtomicBool = AtomicBool::new(false);

/// One thread per portal session owns the session's PipeWire connection; it shows one screen at
/// a time and moves to another one on the same connection. (Two PipeWire clients on one
/// connection garble each other's messages: buffers fail or the process crashes.)
fn spawn_pw_thread(fd: OwnedFd, gen: u64) -> anyhow::Result<()> {
    PW_ALIVE.store(true, Ordering::Relaxed);
    std::thread::Builder::new()
        .name("rf-pipewire".into())
        .spawn(move || {
            let result = pw_thread(fd, gen);
            if SESSION_GEN.load(Ordering::Acquire) != gen {
                return; // a newer session took over
            }
            if let Err(e) = &result {
                tracing::warn!("pipewire thread exited: {e:#}");
            }
            SCREENS.lock().unwrap_or_else(|e| e.into_inner()).clear();
            SCREEN_POS.lock().unwrap_or_else(|e| e.into_inner()).clear();
            READY.store(false, Ordering::Relaxed);
            INPUT_READY.store(false, Ordering::Relaxed);
            PW_ALIVE.store(false, Ordering::Relaxed);
            NEW_FRAME.notify_all();
            if !mutter::active() {
                crate::status::update(|s| s.screen = crate::status::ScreenState::Denied);
            }
            if CLOSED_GEN.load(Ordering::Acquire) == gen {
                DESKTOP_STOPPED.store(true, Ordering::Relaxed);
                crate::status::notice("Screen sharing was stopped on this computer; it starts again with the next connection.");
                crate::sessions::end_all_sharing_stopped();
            } else {
                // The saved permission makes a new session silent: viewers that are still
                // connected get the picture back within seconds. A session that keeps failing
                // before its first frame is retried less and less often.
                let fails = FAILS.fetch_add(1, Ordering::Relaxed).min(4);
                retry_in(Duration::from_secs(2 << fails).min(Duration::from_secs(30)));
                crate::status::notice("Screen sharing stopped; it starts again when a viewer is connected.");
            }
            crate::video::screens_changed();
        })?;
    Ok(())
}

/// Linux evdev button codes.
fn evdev_button(b: MouseButton) -> i32 {
    match b {
        MouseButton::Left => 0x110,
        MouseButton::Right => 0x111,
        MouseButton::Middle => 0x112,
    }
}

/// A pointer position in the picture (physical pixels) as the desktop's logical coordinates.
fn logical_point(x: u32, y: u32) -> (f64, f64) {
    let (fw, fh) = (FRAME_W.load(Ordering::Relaxed), FRAME_H.load(Ordering::Relaxed));
    let (lw, lh) = (LOGICAL_W.load(Ordering::Relaxed), LOGICAL_H.load(Ordering::Relaxed));
    let (mut lx, mut ly) = (x as f64, y as f64);
    if fw > 0 && fh > 0 && lw > 0 && lh > 0 {
        lx = lx * lw as f64 / fw as f64;
        ly = ly * lh as f64 / fh as f64;
    }
    (lx, ly)
}

/// Keysyms that type a text (control characters other than Enter and Tab are left out).
fn text_keysyms(text: &str) -> Vec<u32> {
    text.chars()
        .take(4096)
        .filter_map(|c| match c {
            '\n' | '\r' => Some(0xff0d),
            '\t' => Some(0xff09),
            c if c.is_control() => None,
            c => Some(crate::input::char_keysym(c)),
        })
        .collect()
}

async fn inject(
    rd: &RemoteDesktop,
    session: &ashpd::desktop::Session<RemoteDesktop>,
    node: u32,
    ev: InputEvent,
) -> ashpd::Result<()> {
    match ev {
        InputEvent::MouseMove { x, y } => {
            // x,y are in capture (physical pixel) space; the portal expects logical coordinates.
            let (lx, ly) = logical_point(x, y);
            rd.notify_pointer_motion_absolute(session, node, lx, ly, Default::default())
                .await
        }
        InputEvent::MouseDown { button } => {
            rd.notify_pointer_button(session, evdev_button(button), KeyState::Pressed, Default::default())
                .await
        }
        InputEvent::MouseUp { button } => {
            rd.notify_pointer_button(session, evdev_button(button), KeyState::Released, Default::default())
                .await
        }
        InputEvent::Scroll { dx, dy } => {
            if dy != 0 {
                rd.notify_pointer_axis_discrete(session, Axis::Vertical, dy.clamp(-20, 20), Default::default())
                    .await?;
            }
            if dx != 0 {
                rd.notify_pointer_axis_discrete(session, Axis::Horizontal, dx.clamp(-20, 20), Default::default())
                    .await?;
            }
            Ok(())
        }
        InputEvent::Key { key, down } => {
            let sym = crate::input::keysym(key) as i32;
            let state = if down { KeyState::Pressed } else { KeyState::Released };
            rd.notify_keyboard_keysym(session, sym, state, Default::default()).await
        }
        InputEvent::Text(text) => {
            for sym in text_keysyms(&text) {
                let sym = sym as i32;
                rd.notify_keyboard_keysym(session, sym, KeyState::Pressed, Default::default()).await?;
                rd.notify_keyboard_keysym(session, sym, KeyState::Released, Default::default()).await?;
            }
            Ok(())
        }
    }
}

fn publish(frame: RawFrame) {
    FRAME_W.store(frame.w, Ordering::Relaxed);
    FRAME_H.store(frame.h, Ordering::Relaxed);
    let mut g = LATEST.lock().unwrap_or_else(|e| e.into_inner());
    g.gen = g.gen.wrapping_add(1);
    g.frame = Some(Arc::new(frame));
    drop(g);
    NEW_FRAME.notify_all();
    if !READY.swap(true, Ordering::Relaxed) {
        FAILS.store(0, Ordering::Relaxed);
        tracing::info!("first pipewire frame received: silent capture active");
    }
}

/// Why a screen's stream ended.
enum StreamEnd {
    /// Another screen was chosen.
    Switch,
    /// A newer portal session took over.
    Superseded,
    /// PipeWire or the desktop stopped it.
    Failed(String),
}

fn pw_thread(fd: OwnedFd, gen: u64) -> anyhow::Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextBox::new(mainloop.loop_(), None)?;
    let core = context.connect_fd(fd, None)?;
    // The last screen that showed a picture: a screen that fails at once falls back to it.
    let mut working: Option<u32> = None;
    loop {
        if SESSION_GEN.load(Ordering::Acquire) != gen {
            return Ok(());
        }
        let node = ACTIVE_NODE.load(Ordering::Relaxed);
        set_logical_size(node);
        let (end, frames) = run_stream(&mainloop, &core, node, gen)?;
        if frames {
            working = Some(node);
        }
        match end {
            StreamEnd::Superseded => return Ok(()),
            StreamEnd::Switch => {}
            // A viewer chose another screen meanwhile: that one is opened next anyway.
            StreamEnd::Failed(_) if ACTIVE_NODE.load(Ordering::Relaxed) != node => {}
            StreamEnd::Failed(why) => {
                let Some(back) = working.filter(|w| *w != node && !frames) else {
                    anyhow::bail!("screen stream stopped: {why}");
                };
                tracing::warn!("screen (node {node}) cannot be shown ({why}); back to node {back}");
                working = None;
                let index = SCREENS.lock().ok().and_then(|l| l.iter().position(|(n, _)| *n == back));
                WANT_INDEX.store(index.unwrap_or(0), Ordering::Relaxed);
                // A viewer's newer choice wins over going back.
                let _ = ACTIVE_NODE.compare_exchange(node, back, Ordering::Relaxed, Ordering::Relaxed);
                crate::video::screens_changed();
            }
        }
    }
}

/// Show one screen until another one is chosen, the session is replaced, or the stream fails.
/// Also says whether the screen showed a picture.
fn run_stream(
    mainloop: &pw::main_loop::MainLoopRc,
    core: &pw::core::Core,
    node_id: u32,
    gen: u64,
) -> anyhow::Result<(StreamEnd, bool)> {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    let ended: Rc<RefCell<Option<StreamEnd>>> = Rc::new(RefCell::new(None));
    let format: Rc<Cell<Option<(PixFmt, u32, u32)>>> = Rc::new(Cell::new(None));
    let frames = Rc::new(Cell::new(false));
    let stream = pw::stream::StreamBox::new(
        core,
        "remotefriend-screen",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;

    let _listener = stream
        .add_local_listener_with_user_data(())
        .state_changed({
            let (ended, weak_loop) = (ended.clone(), mainloop.downgrade());
            move |_, _, old, new| {
                tracing::info!("pipewire stream state (node {node_id}): {old:?} -> {new:?}");
                let why = match &new {
                    pw::stream::StreamState::Error(e) => e.clone(),
                    pw::stream::StreamState::Unconnected => "disconnected".to_string(),
                    _ => return,
                };
                let mut ended = ended.borrow_mut();
                if ended.is_none() {
                    *ended = Some(StreamEnd::Failed(why));
                }
                if let Some(ml) = weak_loop.upgrade() {
                    ml.quit();
                }
            }
        })
        .param_changed({
            let format = format.clone();
            move |_, _, id, param| {
                let Some(param) = param else { return };
                if id != spa::param::ParamType::Format.as_raw() {
                    return;
                }
                let Ok((media_type, media_subtype)) = spa::param::format_utils::parse_format(param) else {
                    return;
                };
                if media_type != spa::param::format::MediaType::Video
                    || media_subtype != spa::param::format::MediaSubtype::Raw
                {
                    return;
                }
                let mut info = spa::param::video::VideoInfoRaw::default();
                if info.parse(param).is_err() {
                    return;
                }
                use spa::param::video::VideoFormat as V;
                let size = info.size();
                let fmt = match info.format() {
                    V::BGRx | V::BGRA => PixFmt::Bgrx,
                    V::RGBx | V::RGBA => PixFmt::Rgbx,
                    other => {
                        tracing::warn!("unsupported pipewire format: {other:?}");
                        return;
                    }
                };
                tracing::info!(
                    "pipewire format (node {node_id}): {:?} {}x{} @ {:?}",
                    info.format(),
                    size.width,
                    size.height,
                    info.framerate()
                );
                format.set(Some((fmt, size.width, size.height)));
            }
        })
        .process({
            let (format, frames) = (format.clone(), frames.clone());
            move |stream, _| {
                let Some(mut buffer) = stream.dequeue_buffer() else { return };
                if ACTIVE_NODE.load(Ordering::Relaxed) != node_id || SESSION_GEN.load(Ordering::Relaxed) != gen {
                    return; // this screen is about to be closed
                }
                let Some((fmt, w, h)) = format.get() else { return };
                let datas = buffer.datas_mut();
                if datas.is_empty() || w == 0 || h == 0 || w > 8192 || h > 8192 {
                    return;
                }
                let data = &mut datas[0];
                let chunk_size = data.chunk().size() as usize;
                let stride = match data.chunk().stride() {
                    s if s > 0 => s as usize,
                    _ => w as usize * 4,
                };
                let offset = data.chunk().offset() as usize;
                let need = stride * (h as usize - 1) + w as usize * 4;
                if chunk_size == 0 || stride < w as usize * 4 {
                    return; // empty (metadata-only) buffer
                }
                let copy = |mem: &[u8]| -> Option<Vec<u8>> {
                    let end = offset.checked_add(need)?;
                    mem.get(offset..end).map(|s| s.to_vec())
                };
                let is_memfd = data.type_() == spa::buffer::DataType::MemFd;
                let raw_fd = data.fd();
                let bytes = match data.data() {
                    Some(mem) => copy(mem),
                    None if is_memfd => read_memfd(raw_fd).and_then(|m| copy(&m)),
                    None => None,
                };
                if let Some(bytes) = bytes {
                    frames.set(true);
                    publish(RawFrame { w, h, stride, fmt, data: bytes });
                }
            }
        })
        .register()?;

    let values = format_params()?;
    let mut params = [spa::pod::Pod::from_bytes(&values).ok_or_else(|| anyhow::anyhow!("pod parse"))?];
    stream.connect(
        spa::utils::Direction::Input,
        Some(node_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;
    if let Err(e) = stream.set_active(true) {
        tracing::warn!("pipewire activate failed: {e:#}");
    }
    tracing::info!("pipewire stream connected (node {node_id})");
    // Watch for another screen or a newer session.
    let timer = mainloop.loop_().add_timer({
        let (ended, weak_loop) = (ended.clone(), mainloop.downgrade());
        move |_| {
            let end = if SESSION_GEN.load(Ordering::Acquire) != gen {
                StreamEnd::Superseded
            } else if CLOSED_GEN.load(Ordering::Acquire) == gen {
                StreamEnd::Failed("the desktop stopped sharing".into())
            } else if ACTIVE_NODE.load(Ordering::Relaxed) != node_id {
                StreamEnd::Switch
            } else {
                return;
            };
            let mut ended = ended.borrow_mut();
            if ended.is_none() {
                *ended = Some(end);
            }
            if let Some(ml) = weak_loop.upgrade() {
                ml.quit();
            }
        }
    });
    let _ = timer.update_timer(Some(Duration::from_millis(100)), Some(Duration::from_millis(100)));
    mainloop.run();
    let end = ended.borrow_mut().take().unwrap_or_else(|| StreamEnd::Failed("pipewire loop stopped".into()));
    // Listener and timer go first, then the stream; the connection stays for the next screen.
    drop(timer);
    drop(_listener);
    let _ = stream.disconnect();
    drop(stream);
    Ok((end, frames.get()))
}

/// The stream's format offer: 32-bit packed formats; 30 fps preferred, up to 60 allowed
/// (mutter expects 0..max).
fn format_params() -> anyhow::Result<Vec<u8>> {
    let obj = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaType,
            Id,
            spa::param::format::MediaType::Video
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaSubtype,
            Id,
            spa::param::format::MediaSubtype::Raw
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            spa::param::video::VideoFormat::BGRx,
            spa::param::video::VideoFormat::BGRx,
            spa::param::video::VideoFormat::RGBx,
            spa::param::video::VideoFormat::BGRA,
            spa::param::video::VideoFormat::RGBA,
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            spa::utils::Rectangle { width: 1920, height: 1080 },
            spa::utils::Rectangle { width: 1, height: 1 },
            spa::utils::Rectangle { width: 8192, height: 8192 }
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            spa::utils::Fraction { num: 30, denom: 1 },
            spa::utils::Fraction { num: 0, denom: 1 },
            spa::utils::Fraction { num: 60, denom: 1 }
        ),
    );
    Ok(spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(obj))
        .map_err(|e| anyhow::anyhow!("pod serialize: {e}"))?
        .0
        .into_inner())
}

/// Map the MemFd read-only (if MAP_BUFFERS didn't map it). The fd belongs to the pool, so it is dup'ed.
fn read_memfd(fd: std::os::fd::RawFd) -> Option<memmap2::Mmap> {
    use std::os::fd::FromRawFd;
    if fd < 0 {
        return None;
    }
    let dup = unsafe { libc::dup(fd) };
    if dup < 0 {
        return None;
    }
    let owned: OwnedFd = unsafe { OwnedFd::from_raw_fd(dup) };
    let file = std::fs::File::from(owned);
    let len = file.metadata().ok()?.len() as usize;
    if len == 0 {
        return None;
    }
    unsafe { memmap2::MmapOptions::new().len(len.min(256 * 1024 * 1024)).map(&file).ok() }
}

/// Screen switching against a real PipeWire: run with `--ignored` and RF_PW_TEST_NODES=
/// "node:w:h,node:w:h;node:w:h,node:w:h;..." naming the two screens of three sessions (e.g. of a
/// headless GNOME Shell, recorded through mutter's ScreenCast API: deploy/wayland-test.sh) on the
/// PipeWire of XDG_RUNTIME_DIR. The test connects the way the portal does: one connection,
/// handed over as a file descriptor.
#[cfg(test)]
mod tests {
    use super::*;

    /// The screens of each test session (each portal session has screens of its own).
    fn test_sessions() -> Option<Vec<Vec<(u32, (i32, i32))>>> {
        let spec = std::env::var("RF_PW_TEST_NODES").ok()?;
        let screen = |s: &str| {
            let p: Vec<i64> = s.split(':').map(|v| v.trim().parse().expect("node:w:h")).collect();
            (p[0] as u32, (p[1] as i32, p[2] as i32))
        };
        Some(spec.trim().split(';').map(|session| session.split(',').map(screen).collect()).collect())
    }

    fn connect() -> OwnedFd {
        let dir = std::env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");
        std::os::unix::net::UnixStream::connect(std::path::Path::new(&dir).join("pipewire-0"))
            .expect("PipeWire socket")
            .into()
    }

    /// Waits for a picture of the given size; fails if sharing stops or nothing comes.
    fn expect_picture(last: &mut u64, size: (i32, i32), what: &str) {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(f) = wait_frame(last, Duration::from_millis(200)) {
                if (f.w as i32, f.h as i32) == size {
                    return;
                }
            }
            assert!(PW_ALIVE.load(Ordering::Relaxed), "{what}: sharing stopped");
            assert!(Instant::now() < deadline, "{what}: no {}x{} picture within 8 s", size.0, size.1);
        }
    }

    /// Every check in one test: they share the process-wide capture state.
    #[test]
    #[ignore]
    fn screens_switch_on_one_connection() {
        let Some(sessions) = test_sessions() else {
            eprintln!("RF_PW_TEST_NODES not set: skipped");
            return;
        };
        assert!(sessions.len() >= 3, "three sessions needed");
        let screens = sessions[0].clone();
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        assert!(screens.len() >= 2, "two screens needed");
        let rounds: usize = std::env::var("RF_PW_TEST_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(30);
        let positions = vec![(0, 0); screens.len()];

        // 1. Back and forth between the screens, quickly and slowly.
        let (_, gen) = start_screens(screens.clone(), positions.clone(), connect()).expect("start");
        let mut last = 0u64;
        expect_picture(&mut last, screens[0].1, "start");
        for round in 0..rounds {
            let index = (round + 1) % screens.len();
            assert!(select_screen(index), "round {round}: switch refused");
            expect_picture(&mut last, screens[index].1, &format!("round {round} (screen {index})"));
            assert_eq!(active_screen(), index);
            if round % 5 == 4 {
                std::thread::sleep(Duration::from_millis(700));
            }
        }
        // A burst of choices: only the last one counts.
        for index in [1, 0, 1, 0, 1] {
            select_screen(index % screens.len());
        }
        expect_picture(&mut last, screens[1].1, "after a burst");
        assert_eq!(SESSION_GEN.load(Ordering::Relaxed), gen, "the session restarted while switching");

        // 2. A screen that can't be shown: back to the one that worked, the session goes on.
        let mut with_missing = screens.clone();
        with_missing.push((999_999, (640, 480)));
        SCREENS.lock().unwrap().push((999_999, (640, 480)));
        assert!(select_screen(with_missing.len() - 1));
        let deadline = Instant::now() + Duration::from_secs(15);
        while ACTIVE_NODE.load(Ordering::Relaxed) == 999_999 {
            assert!(PW_ALIVE.load(Ordering::Relaxed), "a missing screen stopped the whole session");
            assert!(Instant::now() < deadline, "no way back from a missing screen within 15 s");
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(active_screen(), 1, "went back to the screen shown before");
        expect_picture(&mut last, screens[1].1, "after the missing screen");
        assert_eq!(SESSION_GEN.load(Ordering::Relaxed), gen);
        SCREENS.lock().unwrap().pop();

        // 3. A new session takes over from the old one (the portal was opened again).
        WANT_INDEX.store(0, Ordering::Relaxed);
        let screens = sessions[1].clone();
        let (_, gen2) = start_screens(screens.clone(), positions.clone(), connect()).expect("second session");
        assert_eq!(gen2, gen + 1);
        expect_picture(&mut last, screens[0].1, "second session");
        std::thread::sleep(Duration::from_millis(500));
        assert!(PW_ALIVE.load(Ordering::Relaxed), "the old session's end stopped the new one");
        assert!(select_screen(1));
        expect_picture(&mut last, screens[1].1, "second session, switched");

        // 4. The chosen screen survives a restart of the sharing.
        let screens = sessions[2].clone();
        let (_, _gen3) = start_screens(screens.clone(), positions, connect()).expect("third session");
        assert_eq!(active_screen(), 1, "a new session starts on the screen chosen last");
        expect_picture(&mut last, screens[1].1, "third session");
        eprintln!("ok: {rounds} switches, burst, missing screen, two takeovers");
    }

    /// Waits for a session that is being opened to share (it starts in the background).
    fn wait_sharing(what: &str) {
        let deadline = Instant::now() + Duration::from_secs(8);
        while !PW_ALIVE.load(Ordering::Relaxed) {
            assert!(Instant::now() < deadline, "{what}: sharing did not start within 8 s");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Sum of differences between two frames in a 32x32 square at (x, y).
    fn patch_difference(a: &RawFrame, b: &RawFrame, x: usize, y: usize) -> u64 {
        let mut sum = 0u64;
        for row in y..y + 32 {
            for col in x..x + 32 {
                for c in 0..3 {
                    let i = |f: &RawFrame| f.data.get(row * f.stride + col * 4 + c).copied().unwrap_or(0) as i64;
                    sum += (i(a) - i(b)).unsigned_abs();
                }
            }
        }
        sum
    }

    /// GNOME's own interfaces on a headless GNOME Shell with two screens (deploy/wayland-test.sh):
    /// nothing runs before a viewer needs it, sharing starts without a dialog on the screen chosen
    /// before, switches, takes mouse and keyboard, closes when nobody watches and opens again.
    #[test]
    #[ignore]
    fn gnome_sharing_without_a_dialog() {
        if std::env::var("RF_MUTTER_TEST").is_err() {
            eprintln!("RF_MUTTER_TEST not set: skipped");
            return;
        }
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        init_runtime(rt.handle().clone());
        let _enter = rt.enter();
        mutter::IDLE_MS.store(600_000, Ordering::Relaxed);
        assert!(rt.block_on(mutter::detect()), "GNOME's remote desktop interface not found");
        let sizes: Vec<(i32, i32)> = mutter::layout().iter().map(|s| (s.w, s.h)).collect();
        assert_eq!(sizes, vec![(1920, 1080), (1280, 1024)], "the test desktop's screens, left to right");
        assert_eq!(desktop_screens().map(|l| l.len()), Some(2));
        assert!(!PW_ALIVE.load(Ordering::Relaxed), "sharing started before anyone needed it");

        // Chosen while nobody watches: shown first.
        assert!(select_screen(1));
        assert_eq!(active_screen(), 1);
        let t0 = Instant::now();
        ensure_started();
        wait_sharing("first picture");
        let mut last = 0u64;
        expect_picture(&mut last, sizes[1], "first picture");
        let first_ms = t0.elapsed().as_millis();
        assert!(input_ready(), "no mouse and keyboard");
        assert_ne!(crate::status::snapshot().screen, crate::status::ScreenState::WaitingPermission);

        for round in 0..20 {
            let index = round % 2;
            assert!(select_screen(index), "round {round}: switch refused");
            expect_picture(&mut last, sizes[index], &format!("round {round}"));
        }

        // The pointer is drawn into the picture: moved there, it changes those pixels.
        assert!(select_screen(0));
        expect_picture(&mut last, sizes[0], "back on screen 1");
        assert!(send_input(InputEvent::MouseMove { x: 100, y: 100 }));
        std::thread::sleep(Duration::from_millis(400));
        let mut before = None;
        while let Some(f) = wait_frame(&mut last, Duration::from_millis(300)) {
            before = Some(f);
        }
        let before = before.or_else(|| LATEST.lock().unwrap().frame.clone()).expect("a picture");
        assert!(send_input(InputEvent::MouseMove { x: 1500, y: 800 }));
        assert!(send_input(InputEvent::Key { key: remote_friend_common::RemoteKey::Shift, down: true }));
        assert!(send_input(InputEvent::Key { key: remote_friend_common::RemoteKey::Shift, down: false }));
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut moved = 0;
        while Instant::now() < deadline && moved < 2000 {
            if let Some(f) = wait_frame(&mut last, Duration::from_millis(200)) {
                moved = patch_difference(&before, &f, 1500, 800);
            }
        }
        assert!(moved >= 2000, "the pointer did not show up where it was moved (difference {moved})");
        assert_eq!(mutter::INPUT_ERRORS.load(Ordering::Relaxed), 0, "GNOME refused input");

        // Nobody watches: the session closes by itself, without counting as a failure.
        mutter::IDLE_MS.store(300, Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(5);
        while PW_ALIVE.load(Ordering::Relaxed) || OPEN_SESSIONS.load(Ordering::Relaxed) > 0 {
            assert!(Instant::now() < deadline, "the unused session did not close");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!input_ready());
        assert!(!DESKTOP_STOPPED.load(Ordering::Relaxed), "an idle close counted as stopped by the desktop");
        assert_eq!(FAILS.load(Ordering::Relaxed), 0, "an idle close counted as a failure");
        assert_eq!(active_screen(), 0, "the choice is kept while closed");

        // The next viewer: open again at once, on the screen chosen last.
        mutter::IDLE_MS.store(600_000, Ordering::Relaxed);
        let t1 = Instant::now();
        ensure_started();
        wait_sharing("reopened");
        expect_picture(&mut last, sizes[0], "reopened");
        let again_ms = t1.elapsed().as_millis();
        assert!(input_ready());
        eprintln!(
            "ok: GNOME without a dialog: first picture {first_ms} ms, 20 switches, pointer and keys, idle close, reopened in {again_ms} ms"
        );
    }
}
