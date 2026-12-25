//! Apply remote input to the local desktop.
//!
//! - Linux Wayland (GNOME/KDE): RemoteDesktop portal (`wayland.rs`).
//! - Linux X11, Windows, macOS: enigo (dedicated thread, in order).
//!
//! Mouse coordinates arrive here in CAPTURE space (physical pixels, before downscaling);
//! the session layer maps them from the sent frame size.

use anyhow::Result;
use remote_friend_common::{InputEvent, MouseButton, RemoteKey};
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Geometry of the captured monitor (enigo expects logical coordinates).
#[derive(Clone, Copy)]
pub(crate) struct CaptureGeo {
    pub scale: f32,
    pub mon_x: i32,
    pub mon_y: i32,
}

static GEO: Mutex<CaptureGeo> = Mutex::new(CaptureGeo { scale: 1.0, mon_x: 0, mon_y: 0 });

pub(crate) fn set_geo(g: CaptureGeo) {
    if let Ok(mut cur) = GEO.lock() {
        *cur = g;
    }
}

/// Tracks held keys/buttons: if the session drops, stuck Ctrl/Shift/mouse buttons are released.
#[derive(Default)]
struct Held {
    keys: HashSet<RemoteKey>,
    buttons: Vec<MouseButton>,
}

static HELD: Mutex<Option<Held>> = Mutex::new(None);

fn track(ev: &InputEvent) {
    let Ok(mut g) = HELD.lock() else { return };
    let held = g.get_or_insert_with(Held::default);
    match ev {
        InputEvent::Key { key, down: true } => {
            held.keys.insert(*key);
        }
        InputEvent::Key { key, down: false } => {
            held.keys.remove(key);
        }
        InputEvent::MouseDown { button } => {
            if !held.buttons.iter().any(|b| same_button(*b, *button)) {
                held.buttons.push(*button);
            }
        }
        InputEvent::MouseUp { button } => held.buttons.retain(|b| !same_button(*b, *button)),
        _ => {}
    }
}

fn same_button(a: MouseButton, b: MouseButton) -> bool {
    std::mem::discriminant(&a) == std::mem::discriminant(&b)
}

/// Call when the session ends: release everything still held down.
pub(crate) fn release_all() {
    let held = HELD.lock().ok().and_then(|mut g| g.take());
    if let Some(held) = held {
        for key in held.keys {
            let _ = dispatch(InputEvent::Key { key, down: false });
        }
        for button in held.buttons {
            let _ = dispatch(InputEvent::MouseUp { button });
        }
    }
}

// ---- the computer's own user comes first ----
//
// A viewer and the person at the computer share one pointer. When the person moves the mouse,
// viewers' input waits until they have left it alone for LOCAL_GRACE. The pointer is watched:
// if it is not where we last put it, someone at the computer moved it. Windows, macOS and
// X11 tell where the pointer is; on Wayland nothing can be done here (the portal hides it).

/// After the computer's user moved the mouse, viewers' input waits this long.
const LOCAL_GRACE: Duration = Duration::from_millis(1500);

/// Where a viewer last put the pointer (in the platform's screen coordinates).
static PUT: Mutex<Option<(i32, i32)>> = Mutex::new(None);
/// Where the watcher expects the pointer: where a viewer put it, or where the computer's user
/// last moved it to (so that their further moves are noticed too).
static EXPECT: Mutex<Option<(i32, i32)>> = Mutex::new(None);
/// When a viewer's move was last put through (a reading right after it may still be stale).
static INJECTED: Mutex<Option<Instant>> = Mutex::new(None);
static LOCAL_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);
static LAST_REMOTE: Mutex<Option<Instant>> = Mutex::new(None);

/// The pointer is where a viewer last put it: their own pointer shows it already, so it isn't
/// drawn into the picture (that would lag behind theirs and make every move a new frame).
pub(crate) fn put_by_viewer(x: i32, y: i32) -> bool {
    PUT.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|(px, py)| (x - px).abs() <= 2 && (y - py).abs() <= 2)
}

/// The computer's user is using the mouse: viewers' input waits.
pub(crate) fn local_user_active() -> bool {
    LOCAL_UNTIL.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|t| Instant::now() < t)
}

/// Where the pointer is now (None where the system doesn't tell): pixels on Windows and X11,
/// points on macOS.
pub(crate) fn pointer() -> Option<(i32, i32)> {
    #[cfg(windows)]
    {
        let mut p = windows::Win32::Foundation::POINT::default();
        // SAFETY: plain Win32 call writing into a local POINT.
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut p) }.ok()?;
        Some((p.x, p.y))
    }
    #[cfg(target_os = "macos")]
    {
        let ev = objc2_core_graphics::CGEvent::new(None)?;
        let p = objc2_core_graphics::CGEvent::location(Some(&ev));
        Some((p.x.round() as i32, p.y.round() as i32))
    }
    #[cfg(target_os = "linux")]
    {
        if crate::wayland::input_ready() {
            return None;
        }
        crate::winlist::pointer()
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    None
}

/// Watch the pointer while viewers use it (started with the first remote move).
fn watch_local_user() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new().name("rf-local-user".into()).spawn(|| {
            // Recent readings where the pointer wasn't where it should be. A viewer may move
            // it 60 times a second, so the person's own moves show only between those: the
            // pointer is read often, and two such readings within a short time are enough.
            let mut misses: Vec<Instant> = Vec::new();
            loop {
                let busy = LAST_REMOTE.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|t| t.elapsed() < Duration::from_secs(30));
                if !busy {
                    misses.clear();
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                }
                std::thread::sleep(Duration::from_millis(8));
                let expected = *EXPECT.lock().unwrap_or_else(|e| e.into_inner());
                let Some((x, y)) = pointer() else { continue };
                // A viewer's move landing during the reading, or just before it: not a miss.
                let settled = INJECTED.lock().unwrap_or_else(|e| e.into_inner()).is_none_or(|t| t.elapsed() > Duration::from_millis(6));
                let Some((px, py)) = expected.filter(|e| Some(*e) == *EXPECT.lock().unwrap_or_else(|e| e.into_inner())) else { continue };
                if !settled || ((x - px).abs() <= 6 && (y - py).abs() <= 6) {
                    continue;
                }
                let now = Instant::now();
                misses.retain(|t| now.duration_since(*t) < Duration::from_millis(200));
                misses.push(now);
                *EXPECT.lock().unwrap_or_else(|e| e.into_inner()) = Some((x, y));
                if misses.len() >= 2 {
                    misses.clear();
                    let was = local_user_active();
                    *LOCAL_UNTIL.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now() + LOCAL_GRACE);
                    if !was {
                        tracing::info!("the computer's user took the mouse: viewers wait");
                        // A drag the viewer started must not continue under the local hand.
                        release_held_buttons();
                    }
                }
            }
        });
    });
}

/// Release only the mouse buttons a viewer holds.
fn release_held_buttons() {
    let buttons = HELD.lock().ok().and_then(|mut g| g.as_mut().map(|h| std::mem::take(&mut h.buttons)));
    for button in buttons.unwrap_or_default() {
        let _ = dispatch(InputEvent::MouseUp { button });
    }
}

/// Queue the input (non-blocking).
pub(crate) fn apply(ev: InputEvent) -> Result<()> {
    *LAST_REMOTE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    watch_local_user();
    // Update the held state only if the event was actually queued; that way a dropped
    // "release" event can still be made up for by release_all().
    let tracked = matches!(ev, InputEvent::Key { .. } | InputEvent::MouseDown { .. } | InputEvent::MouseUp { .. });
    let copy = if tracked { Some(ev.clone()) } else { None };
    dispatch(ev)?;
    if let Some(ev) = copy {
        track(&ev);
    }
    Ok(())
}

fn dispatch(ev: InputEvent) -> Result<()> {
    if std::env::var("RF_INPUT_DRY").map(|v| v == "1").unwrap_or(false) {
        tracing::info!("input (dry-run): {ev:?}");
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if crate::wayland::input_ready() {
        if crate::wayland::send_input(ev) {
            return Ok(());
        }
        anyhow::bail!("portal input queue full/closed");
    }
    enigo_send(ev)
}

/// On Wayland without the portal, show the warning once.
fn warn_wayland_fallback() {
    #[cfg(target_os = "linux")]
    {
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if crate::wayland::is_wayland() && !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::warn!(
                "portal input not ready on Wayland; enigo (X11) can only control XWayland windows"
            );
        }
    }
}

static ENIGO_TX: OnceLock<std::sync::mpsc::SyncSender<InputEvent>> = OnceLock::new();

fn enigo_send(ev: InputEvent) -> Result<()> {
    use std::sync::mpsc::TrySendError;
    warn_wayland_fallback();
    let tx = ENIGO_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<InputEvent>(512);
        std::thread::Builder::new()
            .name("rf-input".into())
            .spawn(move || {
                let mut driver: Option<Driver> = None;
                let (mut retry_at, mut failed) = (Instant::now(), false);
                while let Ok(ev) = rx.recv() {
                    if driver.is_none() && Instant::now() >= retry_at {
                        // Opened again until it works: on macOS the user may allow it only now.
                        match Driver::open() {
                            Ok(d) => driver = Some(d),
                            Err(e) => {
                                if !std::mem::replace(&mut failed, true) {
                                    tracing::error!("failed to open input driver (macOS: Accessibility permission required): {e}");
                                }
                                retry_at = Instant::now() + Duration::from_secs(1);
                            }
                        }
                    }
                    let Some(driver) = driver.as_mut() else { continue };
                    if let Err(e) = enigo_apply(driver, ev) {
                        tracing::warn!("input apply error: {e:#}");
                    }
                }
            })
            .expect("failed to start input thread");
        tx
    });
    match tx.try_send(ev) {
        Ok(()) => Ok(()),
        // For mouse moves the newest position follows right away; dropping the old one
        // beats letting the queue grow and lag seconds behind.
        Err(TrySendError::Full(InputEvent::MouseMove { .. })) => Ok(()),
        Err(TrySendError::Full(_)) => anyhow::bail!("input queue full"),
        Err(TrySendError::Disconnected(_)) => anyhow::bail!("input driver closed"),
    }
}

struct Driver {
    enigo: enigo::Enigo,
    #[cfg(target_os = "macos")]
    typist: crate::mac_keys::Typist,
}

impl Driver {
    fn open() -> Result<Self, enigo::NewConError> {
        // macOS: the app's window asks for the permission (mac.rs), not every key press.
        let settings = enigo::Settings { open_prompt_to_get_permissions: false, ..Default::default() };
        Ok(Driver {
            enigo: enigo::Enigo::new(&settings)?,
            #[cfg(target_os = "macos")]
            typist: Default::default(),
        })
    }

    /// macOS: letters are pressed by key code or typed as text, never through enigo's own
    /// layout lookup, which macOS allows only on the main thread (it ends the app otherwise).
    #[cfg(target_os = "macos")]
    fn char_key(&mut self, c: char, down: bool) -> Result<()> {
        use crate::mac_keys::Act;
        use enigo::{Direction, Keyboard};
        let layout = if down { crate::mac::layout() } else { None };
        match self.typist.char_key(c, down, layout.as_ref()) {
            Act::Press(code) => self.enigo.raw(code, Direction::Press)?,
            Act::Release(code) => self.enigo.raw(code, Direction::Release)?,
            Act::Type(c) => self.enigo.text(c.encode_utf8(&mut [0; 4]))?,
            Act::Nothing => {}
        }
        Ok(())
    }
}

fn enigo_apply(driver: &mut Driver, ev: InputEvent) -> Result<()> {
    use enigo::{Axis, Coordinate, Direction, Keyboard, Mouse};
    #[cfg(target_os = "macos")]
    if let InputEvent::Key { key, down } = &ev {
        let mods = &mut driver.typist.mods;
        match key {
            RemoteKey::Char(c) => return driver.char_key(*c, *down),
            RemoteKey::Shift => mods.shift = *down,
            RemoteKey::Ctrl => mods.ctrl = *down,
            RemoteKey::Alt => mods.alt = *down,
            RemoteKey::Meta => mods.meta = *down,
            _ => {}
        }
    }
    let enigo = &mut driver.enigo;
    match ev {
        InputEvent::MouseMove { x, y } => {
            let g = *GEO.lock().unwrap();
            // Windows: this process is per-monitor DPI aware, so capture, monitor position and
            // SetCursorPos all use physical pixels on the whole virtual desktop (every monitor,
            // any scaling). enigo's absolute move only covers the primary monitor.
            #[cfg(windows)]
            {
                let _ = enigo;
                let (px, py) = (g.mon_x + x as i32, g.mon_y + y as i32);
                // SAFETY: plain Win32 call with integer coordinates.
                unsafe { windows::Win32::UI::WindowsAndMessaging::SetCursorPos(px, py) }
                    .map_err(|e| anyhow::anyhow!("SetCursorPos: {e}"))?;
                *PUT.lock().unwrap_or_else(|e| e.into_inner()) = Some((px, py));
                *EXPECT.lock().unwrap_or_else(|e| e.into_inner()) = Some((px, py));
                *INJECTED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            }
            // macOS: capture is in pixels (Retina), the pointer in points.
            #[cfg(not(windows))]
            {
                let lx = g.mon_x + (x as f32 / g.scale).round() as i32;
                let ly = g.mon_y + (y as f32 / g.scale).round() as i32;
                enigo.move_mouse(lx, ly, Coordinate::Abs)?;
                *PUT.lock().unwrap_or_else(|e| e.into_inner()) = Some((lx, ly));
                *EXPECT.lock().unwrap_or_else(|e| e.into_inner()) = Some((lx, ly));
                *INJECTED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            }
        }
        InputEvent::MouseDown { button } => enigo.button(map_btn(button), Direction::Press)?,
        InputEvent::MouseUp { button } => enigo.button(map_btn(button), Direction::Release)?,
        InputEvent::Scroll { dx, dy } => {
            if dy != 0 {
                enigo.scroll(dy.clamp(-20, 20), Axis::Vertical)?;
            }
            if dx != 0 {
                enigo.scroll(dx.clamp(-20, 20), Axis::Horizontal)?;
            }
        }
        InputEvent::Key { key, down } => {
            let dir = if down { Direction::Press } else { Direction::Release };
            enigo.key(map_key(key), dir)?;
        }
        InputEvent::Text(text) => {
            let clean: String = text
                .chars()
                .take(4096)
                .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
                .collect();
            // macOS: Return and Tab as keys; enigo puts an invisible character before each line.
            #[cfg(target_os = "macos")]
            for (i, line) in clean.split('\n').enumerate() {
                if i > 0 {
                    enigo.key(enigo::Key::Return, Direction::Click)?;
                }
                for (i, part) in line.split('\t').enumerate() {
                    if i > 0 {
                        enigo.key(enigo::Key::Tab, Direction::Click)?;
                    }
                    enigo.text(part)?;
                }
            }
            #[cfg(not(target_os = "macos"))]
            if !clean.is_empty() {
                enigo.text(&clean)?;
            }
        }
    }
    Ok(())
}

fn map_btn(b: MouseButton) -> enigo::Button {
    match b {
        MouseButton::Left => enigo::Button::Left,
        MouseButton::Right => enigo::Button::Right,
        MouseButton::Middle => enigo::Button::Middle,
    }
}

fn map_key(k: RemoteKey) -> enigo::Key {
    use enigo::Key as K;
    use RemoteKey as R;
    match k {
        R::Char(c) => K::Unicode(c),
        R::Enter => K::Return,
        R::Tab => K::Tab,
        R::Backspace => K::Backspace,
        R::Escape => K::Escape,
        R::Delete => K::Delete,
        R::Insert => insert_key(),
        R::Home => K::Home,
        R::End => K::End,
        R::PageUp => K::PageUp,
        R::PageDown => K::PageDown,
        R::Up => K::UpArrow,
        R::Down => K::DownArrow,
        R::Left => K::LeftArrow,
        R::Right => K::RightArrow,
        R::F1 => K::F1,
        R::F2 => K::F2,
        R::F3 => K::F3,
        R::F4 => K::F4,
        R::F5 => K::F5,
        R::F6 => K::F6,
        R::F7 => K::F7,
        R::F8 => K::F8,
        R::F9 => K::F9,
        R::F10 => K::F10,
        R::F11 => K::F11,
        R::F12 => K::F12,
        R::Shift => K::Shift,
        R::Ctrl => K::Control,
        R::Alt => K::Alt,
        R::Meta => K::Meta,
        R::CapsLock => K::CapsLock,
        R::NumLock => numlock_key(),
        R::PrintScreen => print_key(),
        R::Pause => pause_key(),
    }
}

// These keys have no macOS equivalent; fall back to a harmless key.
#[cfg(not(target_os = "macos"))]
fn insert_key() -> enigo::Key {
    enigo::Key::Insert
}
#[cfg(target_os = "macos")]
fn insert_key() -> enigo::Key {
    enigo::Key::Help
}
#[cfg(not(target_os = "macos"))]
fn numlock_key() -> enigo::Key {
    enigo::Key::Numlock
}
#[cfg(target_os = "macos")]
fn numlock_key() -> enigo::Key {
    enigo::Key::Shift
}
#[cfg(not(target_os = "macos"))]
fn print_key() -> enigo::Key {
    enigo::Key::PrintScr
}
#[cfg(target_os = "macos")]
fn print_key() -> enigo::Key {
    enigo::Key::F13
}
#[cfg(not(target_os = "macos"))]
fn pause_key() -> enigo::Key {
    enigo::Key::Pause
}
#[cfg(target_os = "macos")]
fn pause_key() -> enigo::Key {
    enigo::Key::F15
}

/// X11 keysym (for the Wayland portal's `NotifyKeyboardKeysym`).
#[allow(dead_code)]
pub(crate) fn keysym(k: RemoteKey) -> u32 {
    use RemoteKey as R;
    match k {
        R::Char(c) => char_keysym(c),
        R::Enter => 0xff0d,
        R::Tab => 0xff09,
        R::Backspace => 0xff08,
        R::Escape => 0xff1b,
        R::Delete => 0xffff,
        R::Insert => 0xff63,
        R::Home => 0xff50,
        R::End => 0xff57,
        R::PageUp => 0xff55,
        R::PageDown => 0xff56,
        R::Up => 0xff52,
        R::Down => 0xff54,
        R::Left => 0xff51,
        R::Right => 0xff53,
        R::F1 => 0xffbe,
        R::F2 => 0xffbf,
        R::F3 => 0xffc0,
        R::F4 => 0xffc1,
        R::F5 => 0xffc2,
        R::F6 => 0xffc3,
        R::F7 => 0xffc4,
        R::F8 => 0xffc5,
        R::F9 => 0xffc6,
        R::F10 => 0xffc7,
        R::F11 => 0xffc8,
        R::F12 => 0xffc9,
        R::Shift => 0xffe1,
        R::Ctrl => 0xffe3,
        R::Alt => 0xffe9,
        R::Meta => 0xffeb,
        R::CapsLock => 0xffe5,
        R::NumLock => 0xff7f,
        R::PrintScreen => 0xff61,
        R::Pause => 0xff13,
    }
}

/// Unicode character -> keysym. Latin-1 maps directly; Turkish letters use the classic keysyms
/// (xkb layouts include them); everything else uses a Unicode keysym (0x01000000 + code point).
#[allow(dead_code)]
pub(crate) fn char_keysym(c: char) -> u32 {
    let cp = c as u32;
    match c {
        'ş' => 0x1ba,
        'Ş' => 0x1aa,
        'ğ' => 0x2bb,
        'Ğ' => 0x2ab,
        'ı' => 0x2b9,
        'İ' => 0x2a9,
        '€' => 0x20ac,
        _ if (0x20..=0x7e).contains(&cp) || (0xa0..=0xff).contains(&cp) => cp,
        _ => 0x0100_0000 + cp,
    }
}

/// Browser `KeyboardEvent.key` -> RemoteKey. A single character is a letter; anything else is a key name.
pub(crate) fn key_from_web(code: &str) -> Option<RemoteKey> {
    let mut chars = code.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return Some(RemoteKey::Char(c));
    }
    Some(match code {
        "Enter" => RemoteKey::Enter,
        "Tab" => RemoteKey::Tab,
        "Backspace" => RemoteKey::Backspace,
        "Escape" | "Esc" => RemoteKey::Escape,
        "Delete" | "Del" => RemoteKey::Delete,
        "Insert" => RemoteKey::Insert,
        "Home" => RemoteKey::Home,
        "End" => RemoteKey::End,
        "PageUp" => RemoteKey::PageUp,
        "PageDown" => RemoteKey::PageDown,
        "ArrowUp" | "Up" => RemoteKey::Up,
        "ArrowDown" | "Down" => RemoteKey::Down,
        "ArrowLeft" | "Left" => RemoteKey::Left,
        "ArrowRight" | "Right" => RemoteKey::Right,
        "F1" => RemoteKey::F1,
        "F2" => RemoteKey::F2,
        "F3" => RemoteKey::F3,
        "F4" => RemoteKey::F4,
        "F5" => RemoteKey::F5,
        "F6" => RemoteKey::F6,
        "F7" => RemoteKey::F7,
        "F8" => RemoteKey::F8,
        "F9" => RemoteKey::F9,
        "F10" => RemoteKey::F10,
        "F11" => RemoteKey::F11,
        "F12" => RemoteKey::F12,
        "Shift" => RemoteKey::Shift,
        "Control" => RemoteKey::Ctrl,
        "Alt" | "AltGraph" => RemoteKey::Alt,
        "Meta" | "OS" | "Super" => RemoteKey::Meta,
        "CapsLock" => RemoteKey::CapsLock,
        "NumLock" => RemoteKey::NumLock,
        "PrintScreen" => RemoteKey::PrintScreen,
        "Pause" => RemoteKey::Pause,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keysyms_for_common_characters() {
        assert_eq!(char_keysym('a'), 0x61);
        assert_eq!(char_keysym('ç'), 0xe7);
        assert_eq!(char_keysym('ş'), 0x1ba);
        assert_eq!(char_keysym('я'), 0x0100_044f);
        assert_eq!(keysym(RemoteKey::Enter), 0xff0d);
    }

    #[test]
    fn web_key_names() {
        assert_eq!(key_from_web("a"), Some(RemoteKey::Char('a')));
        assert_eq!(key_from_web("ğ"), Some(RemoteKey::Char('ğ')));
        assert_eq!(key_from_web(" "), Some(RemoteKey::Char(' ')));
        assert_eq!(key_from_web("ArrowLeft"), Some(RemoteKey::Left));
        assert_eq!(key_from_web("Dead"), None);
    }
}
