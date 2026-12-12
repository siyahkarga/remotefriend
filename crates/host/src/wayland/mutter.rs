//! GNOME: screen sharing and remote control through mutter's own D-Bus interfaces
//! (org.gnome.Mutter.RemoteDesktop and ScreenCast, the ones GNOME's own remote desktop uses).
//!
//! The portal asks with a dialog that often opens behind other windows, and keeps the answer only
//! for one app name and only when everything was ticked: viewers away from the computer then got
//! no picture. Here nothing is asked: RemoteFriends' own rules decide (who may connect, Control,
//! which screens are shared), and GNOME shows its sharing icon in the top bar while someone
//! watches, with Stop there. A session opens when a viewer needs the picture and closes 20 s after
//! the last one left, so the icon is not there for nothing. Desktops without these interfaces
//! (KDE, wlroots) use the portal; RF_USE_PORTAL=1 forces it on GNOME too.

use std::collections::HashMap;

use futures_util::StreamExt;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use super::*;

const RD_NAME: &str = "org.gnome.Mutter.RemoteDesktop";
const SC_NAME: &str = "org.gnome.Mutter.ScreenCast";
const DC_NAME: &str = "org.gnome.Mutter.DisplayConfig";

/// One screen as mutter arranges it, in logical pixels.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Screen {
    pub connector: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub primary: bool,
}

/// Mutter's interfaces are used (decided once, at start; given up if they refuse).
static ACTIVE: AtomicBool = AtomicBool::new(false);
static DETECTED: tokio::sync::OnceCell<bool> = tokio::sync::OnceCell::const_new();
/// The desktop's screens, left to right; known without a session.
static LAYOUT: Mutex<Vec<Screen>> = Mutex::new(Vec::new());
/// Counts changes of the screens (plugged in, moved, resolution).
static LAYOUT_GEN: AtomicU64 = AtomicU64::new(0);
/// An unused session closes after this long (tests shorten it).
pub(super) static IDLE_MS: AtomicU64 = AtomicU64::new(20_000);
/// Input calls mutter refused (tests check it stays 0).
pub(super) static INPUT_ERRORS: AtomicU64 = AtomicU64::new(0);

pub(super) fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

pub(super) fn layout() -> Vec<Screen> {
    LAYOUT.lock().map(|l| l.clone()).unwrap_or_default()
}

/// Finds out once whether mutter's interfaces answer; from then on follows screen changes.
pub(super) async fn detect() -> bool {
    *DETECTED
        .get_or_init(|| async {
            if std::env::var("RF_USE_PORTAL").is_ok_and(|v| v == "1") {
                return false;
            }
            match probe().await {
                Ok(conn) => {
                    ACTIVE.store(true, Ordering::Relaxed);
                    tokio::spawn(follow_layout(conn));
                    true
                }
                Err(e) => {
                    tracing::info!("GNOME's remote desktop interface is not available ({e:#}); using the portal");
                    false
                }
            }
        })
        .await
}

async fn probe() -> anyhow::Result<zbus::Connection> {
    let conn = zbus::Connection::session().await?;
    let rd = zbus::Proxy::new(&conn, RD_NAME, "/org/gnome/Mutter/RemoteDesktop", RD_NAME).await?;
    let version: i32 = rd.get_property("Version").await?;
    let sc = zbus::Proxy::new(&conn, SC_NAME, "/org/gnome/Mutter/ScreenCast", SC_NAME).await?;
    let _: i32 = sc.get_property("Version").await?;
    let screens = read_layout(&conn).await?;
    anyhow::ensure!(!screens.is_empty(), "the desktop reports no screen");
    tracing::info!(
        "GNOME remote desktop interface (version {version}): {} screen(s), shared without a permission dialog",
        screens.len()
    );
    // Viewers start on the main screen.
    if let Some(i) = screens.iter().position(|s| s.primary) {
        WANT_INDEX.store(i, Ordering::Relaxed);
    }
    *LAYOUT.lock().unwrap_or_else(|e| e.into_inner()) = screens;
    Ok(conn)
}

type Spec = (String, String, String, String);
type Mode = (String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>);
type Monitor = (Spec, Vec<Mode>, HashMap<String, OwnedValue>);
type Logical = (i32, i32, f64, u32, bool, Vec<Spec>, HashMap<String, OwnedValue>);
type State = (u32, Vec<Monitor>, Vec<Logical>, HashMap<String, OwnedValue>);

/// The desktop's screens (DisplayConfig.GetCurrentState), sorted left to right.
async fn read_layout(conn: &zbus::Connection) -> anyhow::Result<Vec<Screen>> {
    let dc = zbus::Proxy::new(conn, DC_NAME, "/org/gnome/Mutter/DisplayConfig", DC_NAME).await?;
    let (_, monitors, logical, props): State = dc.call("GetCurrentState", &()).await?;
    // Layout mode 1: positions and sizes are logical (a mode divided by its scale); 2: physical.
    let scaled = props.get("layout-mode").and_then(|v| u32::try_from(v).ok()).unwrap_or(1) == 1;
    let mut list = Vec::new();
    for (x, y, scale, transform, primary, specs, _) in logical {
        let Some(spec) = specs.first() else { continue };
        let current = monitors
            .iter()
            .filter(|m| m.0 .0 == spec.0)
            .flat_map(|m| m.1.iter())
            .find(|mode| mode.6.get("is-current").and_then(|v| bool::try_from(v).ok()).unwrap_or(false));
        let Some(mode) = current else { continue };
        let (mut w, mut h) = (mode.1, mode.2);
        // Odd transforms turn the screen by 90 or 270 degrees.
        if transform % 2 == 1 {
            std::mem::swap(&mut w, &mut h);
        }
        if scaled && scale > 0.0 {
            w = (w as f64 / scale).round() as i32;
            h = (h as f64 / scale).round() as i32;
        }
        list.push(Screen { connector: spec.0.clone(), x, y, w, h, primary });
    }
    list.sort_by_key(|s| (s.x, s.y));
    Ok(list)
}

/// Keeps the screen list current; a running session restarts with the new screens.
async fn follow_layout(conn: zbus::Connection) {
    let Ok(dc) = zbus::Proxy::new(&conn, DC_NAME, "/org/gnome/Mutter/DisplayConfig", DC_NAME).await else { return };
    let Ok(mut changes) = dc.receive_signal("MonitorsChanged").await else { return };
    while changes.next().await.is_some() {
        let Ok(screens) = read_layout(&conn).await else { continue };
        let mut layout = LAYOUT.lock().unwrap_or_else(|e| e.into_inner());
        if *layout == screens || screens.is_empty() {
            continue;
        }
        tracing::info!("screens changed: {} screen(s)", screens.len());
        let n = screens.len();
        *layout = screens;
        drop(layout);
        let _ = WANT_INDEX.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |i| Some(i.min(n - 1)));
        LAYOUT_GEN.fetch_add(1, Ordering::AcqRel);
        crate::video::screens_changed();
    }
}

/// Mutter turned the request down for good (no such interface, access denied): use the portal.
pub(super) fn refused(e: &anyhow::Error) -> bool {
    e.chain().any(|c| match c.downcast_ref::<zbus::Error>() {
        Some(zbus::Error::MethodError(name, _, _)) => [
            "org.freedesktop.DBus.Error.AccessDenied",
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "org.freedesktop.DBus.Error.UnknownMethod",
            "org.freedesktop.DBus.Error.UnknownObject",
            "org.freedesktop.DBus.Error.UnknownInterface",
            "org.freedesktop.DBus.Error.NotSupported",
        ]
        .contains(&name.as_str()),
        _ => false,
    })
}

/// Stops using mutter for the rest of this run (the portal takes over).
pub(super) fn give_up() {
    ACTIVE.store(false, Ordering::Relaxed);
}

/// The PipeWire daemon of this login (mutter's streams live there, not behind a portal).
fn pipewire_socket() -> anyhow::Result<OwnedFd> {
    let dir = std::env::var_os("PIPEWIRE_RUNTIME_DIR")
        .or_else(|| std::env::var_os("XDG_RUNTIME_DIR"))
        .ok_or_else(|| anyhow::anyhow!("XDG_RUNTIME_DIR is not set"))?;
    let name = std::env::var("PIPEWIRE_REMOTE").unwrap_or_else(|_| "pipewire-0".into());
    let path = std::path::Path::new(&dir).join(name);
    let sock = std::os::unix::net::UnixStream::connect(&path)
        .map_err(|e| anyhow::anyhow!("PipeWire at {}: {e}", path.display()))?;
    Ok(sock.into())
}

fn pair(params: &HashMap<String, OwnedValue>, key: &str) -> Option<(i32, i32)> {
    let v: Value<'static> = params.get(key)?.try_clone().ok()?.into();
    <(i32, i32)>::try_from(v).ok()
}

/// Opens a session with every screen and starts the picture on the one chosen last; input goes
/// to mutter for as long as the session lives.
pub(super) async fn session() -> anyhow::Result<()> {
    let conn = zbus::Connection::session().await?;
    let screens = read_layout(&conn).await?;
    anyhow::ensure!(!screens.is_empty(), "the desktop reports no screen");
    let layout_gen = LAYOUT_GEN.load(Ordering::Acquire);
    *LAYOUT.lock().unwrap_or_else(|e| e.into_inner()) = screens.clone();

    let rd = zbus::Proxy::new(&conn, RD_NAME, "/org/gnome/Mutter/RemoteDesktop", RD_NAME).await?;
    let rd_path: OwnedObjectPath = rd.call("CreateSession", &()).await?;
    let rds = zbus::Proxy::new(&conn, RD_NAME, rd_path, "org.gnome.Mutter.RemoteDesktop.Session").await?;
    let id: String = rds.get_property("SessionId").await?;
    let sc = zbus::Proxy::new(&conn, SC_NAME, "/org/gnome/Mutter/ScreenCast", SC_NAME).await?;
    let link = HashMap::from([("remote-desktop-session-id", Value::from(id.as_str()))]);
    let sc_path: OwnedObjectPath = sc.call("CreateSession", &(link,)).await?;
    let scs = zbus::Proxy::new(&conn, SC_NAME, sc_path, "org.gnome.Mutter.ScreenCast.Session").await?;
    let mut streams = Vec::new();
    for s in &screens {
        // Cursor mode 1: the pointer is drawn into the picture.
        let options = HashMap::from([("cursor-mode", Value::U32(1))]);
        let path: OwnedObjectPath = scs.call("RecordMonitor", &(s.connector.as_str(), options)).await?;
        let stream = zbus::Proxy::new(&conn, SC_NAME, path.clone(), "org.gnome.Mutter.ScreenCast.Stream").await?;
        let added = stream.receive_signal("PipeWireStreamAdded").await?;
        streams.push((path, stream, added));
    }
    let closed = rds.receive_signal("Closed").await?;
    // Until it is started, dropping the connection (end of this function) discards the session.
    rds.call::<_, _, ()>("Start", &()).await?;
    let started = async {
        let mut list = Vec::new();
        let mut positions = Vec::new();
        let mut paths = HashMap::new();
        for ((path, stream, mut added), s) in streams.into_iter().zip(&screens) {
            let msg = tokio::time::timeout(Duration::from_secs(5), added.next())
                .await
                .ok()
                .flatten()
                .ok_or_else(|| anyhow::anyhow!("no picture stream for screen {}", s.connector))?;
            let node: u32 = msg.body().deserialize()?;
            let params: HashMap<String, OwnedValue> = stream.get_property("Parameters").await.unwrap_or_default();
            list.push((node, pair(&params, "size").unwrap_or((s.w, s.h))));
            positions.push(pair(&params, "position").unwrap_or((s.x, s.y)));
            paths.insert(node, path);
        }
        anyhow::Ok((list, positions, paths, pipewire_socket()?))
    };
    let (list, positions, paths, fd) = match started.await {
        Ok(v) => v,
        Err(e) => {
            stop(&rds).await;
            return Err(e);
        }
    };
    CURSOR_EMBEDDED.store(true, Ordering::Relaxed);
    let open = OpenSession::new();
    let count = list.len();
    let (node, gen) = match start_screens(list, positions, fd) {
        Ok(v) => v,
        Err(e) => {
            stop(&rds).await;
            return Err(e);
        }
    };
    tracing::info!("GNOME sharing started without a dialog: {count} screen(s), showing node {node}");
    crate::status::update(|s| s.screen = crate::status::ScreenState::Ready);
    crate::video::screens_changed();

    let (tx, rx) = tokio::sync::mpsc::channel::<InputEvent>(4096);
    *INPUT_TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
    INPUT_READY.store(true, Ordering::Release);
    tokio::spawn(run(conn, rds, closed, rx, paths, gen, layout_gen, open));
    Ok(())
}

async fn stop(rds: &zbus::Proxy<'_>) {
    let _ = tokio::time::timeout(Duration::from_secs(3), rds.call::<_, _, ()>("Stop", &())).await;
}

/// Why a session ended.
#[derive(Debug, PartialEq)]
enum End {
    /// Nobody watched for a while.
    Idle,
    /// Screens were added, removed or changed.
    Screens,
    /// Stopped in GNOME's top bar.
    Desktop,
    /// A newer session took over, or the picture stopped.
    Over,
}

#[allow(clippy::too_many_arguments)]
async fn run(
    conn: zbus::Connection,
    rds: zbus::Proxy<'static>,
    mut closed: zbus::proxy::SignalStream<'static>,
    mut rx: tokio::sync::mpsc::Receiver<InputEvent>,
    paths: HashMap<u32, OwnedObjectPath>,
    gen: u64,
    layout_gen: u64,
    open: OpenSession,
) {
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let mut idle_since: Option<Instant> = None;
    let end = loop {
        tokio::select! {
            m = closed.next() => {
                if m.is_some() && SESSION_GEN.load(Ordering::Acquire) == gen {
                    tracing::info!("screen sharing was stopped on this computer (GNOME's top bar)");
                    CLOSED_GEN.store(gen, Ordering::Release);
                }
                break End::Desktop;
            }
            ev = rx.recv() => {
                // None: a newer session took the input queue over.
                let Some(ev) = ev else { break End::Over };
                if let Err(e) = inject(&rds, &paths, ev).await {
                    let n = INPUT_ERRORS.fetch_add(1, Ordering::Relaxed) + 1;
                    if n <= 3 || n % 100 == 0 {
                        tracing::warn!("GNOME input error ({n}): {e}");
                    }
                }
            }
            _ = tick.tick() => {
                if !session_current(gen) {
                    break End::Over;
                }
                if LAYOUT_GEN.load(Ordering::Acquire) != layout_gen {
                    break End::Screens;
                }
                if crate::sessions::count() > 0 {
                    idle_since = None;
                } else if idle_since.get_or_insert_with(Instant::now).elapsed()
                    >= Duration::from_millis(IDLE_MS.load(Ordering::Relaxed))
                {
                    break End::Idle;
                }
            }
        }
    };
    tracing::info!("GNOME sharing session ends ({end:?})");
    if matches!(end, End::Idle | End::Screens) {
        retire(gen);
    }
    if SESSION_GEN.load(Ordering::Acquire) == gen {
        INPUT_READY.store(false, Ordering::Release);
        *INPUT_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    if end != End::Desktop {
        stop(&rds).await;
    }
    drop(open);
    drop(conn);
}

/// Ends session `gen` on purpose: its PipeWire thread stands down without counting a failure,
/// and the next viewer (or the one still connected, after a screen change) opens a new one.
fn retire(gen: u64) {
    if SESSION_GEN.compare_exchange(gen, gen + 1, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return;
    }
    READY.store(false, Ordering::Relaxed);
    PW_ALIVE.store(false, Ordering::Relaxed);
    INPUT_READY.store(false, Ordering::Release);
    *INPUT_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
    SCREENS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    SCREEN_POS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    NEXT_ATTEMPT_MS.store(0, Ordering::Relaxed);
    NEW_FRAME.notify_all();
    crate::video::screens_changed();
}

async fn inject(rds: &zbus::Proxy<'_>, paths: &HashMap<u32, OwnedObjectPath>, ev: InputEvent) -> zbus::Result<()> {
    match ev {
        InputEvent::MouseMove { x, y } => {
            let Some(path) = paths.get(&ACTIVE_NODE.load(Ordering::Relaxed)) else { return Ok(()) };
            let (lx, ly) = logical_point(x, y);
            rds.call("NotifyPointerMotionAbsolute", &(path.as_str(), lx, ly)).await
        }
        InputEvent::MouseDown { button } => rds.call("NotifyPointerButton", &(evdev_button(button), true)).await,
        InputEvent::MouseUp { button } => rds.call("NotifyPointerButton", &(evdev_button(button), false)).await,
        InputEvent::Scroll { dx, dy } => {
            // Axis 0: vertical, 1: horizontal; positive steps scroll down or right.
            if dy != 0 {
                rds.call::<_, _, ()>("NotifyPointerAxisDiscrete", &(0u32, dy.clamp(-20, 20))).await?;
            }
            if dx != 0 {
                rds.call::<_, _, ()>("NotifyPointerAxisDiscrete", &(1u32, dx.clamp(-20, 20))).await?;
            }
            Ok(())
        }
        InputEvent::Key { key, down } => rds.call("NotifyKeyboardKeysym", &(crate::input::keysym(key), down)).await,
        InputEvent::Text(text) => {
            for sym in text_keysyms(&text) {
                rds.call::<_, _, ()>("NotifyKeyboardKeysym", &(sym, true)).await?;
                rds.call::<_, _, ()>("NotifyKeyboardKeysym", &(sym, false)).await?;
            }
            Ok(())
        }
    }
}
