//! The computer's clipboard (text), kept in sync with viewers that are allowed to use it.
//!
//! One thread owns the system clipboard: it applies text sent by viewers and polls for
//! changes made on this computer, which are published to the sessions.

use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::broadcast;

/// Longest text synced (bigger clipboards are not sent).
pub(crate) const MAX_TEXT: usize = 256 * 1024;
const POLL: Duration = Duration::from_millis(700);

fn hub() -> &'static broadcast::Sender<String> {
    static HUB: OnceLock<broadcast::Sender<String>> = OnceLock::new();
    HUB.get_or_init(|| broadcast::channel(8).0)
}

/// The system clipboard, opened again when its connection breaks.
///
/// On Linux arboard keeps one X11 connection per process, served by a worker thread. When the
/// X server closes that connection the worker ends, and every later call fails: arboard only
/// forgets a connection when the last handle is dropped *with the worker still holding one*
/// (it counts three owners: its global, the worker and the handle). Holding two handles lets a
/// dead connection be forgotten too: dropping one of them then finds the three owners (global +
/// two handles), and the next `Clipboard::new()` connects afresh.
struct Board {
    cb: Option<(arboard::Clipboard, arboard::Clipboard)>,
    retry_at: std::time::Instant,
    failures: u32,
}

impl Board {
    fn new() -> Self {
        Board { cb: None, retry_at: std::time::Instant::now(), failures: 0 }
    }

    fn get(&mut self) -> Option<&mut arboard::Clipboard> {
        if self.cb.is_none() && std::time::Instant::now() >= self.retry_at {
            match arboard::Clipboard::new().and_then(|a| Ok((a, arboard::Clipboard::new()?))) {
                Ok(pair) => {
                    if self.failures > 0 {
                        tracing::info!("clipboard sync works again");
                    }
                    self.cb = Some(pair);
                }
                Err(e) => self.broken(&e),
            }
        }
        self.cb.as_mut().map(|(a, _)| a)
    }

    /// A call failed: "no text on the clipboard" is normal, anything else closes the connection.
    fn failed(&mut self, e: &arboard::Error) {
        if !matches!(e, arboard::Error::ContentNotAvailable | arboard::Error::ConversionFailure) {
            if let Some((a, b)) = self.cb.take() {
                drop(b);
                drop(a);
            }
            self.broken(e);
        }
    }

    fn broken(&mut self, e: &arboard::Error) {
        if self.failures == 0 {
            tracing::info!("clipboard sync unavailable ({e}); trying again");
        }
        self.failures += 1;
        // 2 s, 4 s, ... up to a minute between attempts.
        let wait = Duration::from_secs((2u64 << self.failures.min(5)).min(60));
        self.retry_at = std::time::Instant::now() + wait;
    }

    fn ok(&mut self) {
        self.failures = 0;
    }
}

/// Commands for the clipboard thread (started on first use).
fn thread() -> &'static Mutex<Option<Sender<String>>> {
    static TX: OnceLock<Mutex<Option<Sender<String>>>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = channel::<String>();
        let started = std::thread::Builder::new().name("rf-clipboard".into()).spawn(move || {
            let mut board = Board::new();
            // Text that is already known (set by a viewer or already sent): no echo.
            let mut known = board.get().and_then(|cb| cb.get_text().ok()).unwrap_or_default();
            loop {
                match rx.recv_timeout(POLL) {
                    Ok(text) => {
                        // A broken connection is opened again once at once; text that still
                        // can't be placed is dropped (the viewer can copy it again).
                        for attempt in 0..2 {
                            let Some(cb) = board.get() else { break };
                            match cb.set_text(text.clone()) {
                                Ok(()) => {
                                    board.ok();
                                    known = text;
                                    break;
                                }
                                Err(e) => {
                                    board.failed(&e);
                                    if attempt == 0 {
                                        board.retry_at = std::time::Instant::now();
                                    }
                                }
                            }
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        if hub().receiver_count() == 0 {
                            continue;
                        }
                        let Some(cb) = board.get() else { continue };
                        match cb.get_text() {
                            Ok(text) => {
                                board.ok();
                                if text != known && !text.is_empty() && text.len() <= MAX_TEXT {
                                    known = text.clone();
                                    let _ = hub().send(text);
                                }
                            }
                            Err(e) => board.failed(&e),
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        Mutex::new(started.ok().map(|_| tx))
    })
}

/// Changes of this computer's clipboard (while subscribed).
pub(crate) fn subscribe() -> broadcast::Receiver<String> {
    let _ = thread();
    hub().subscribe()
}

/// Put text from a viewer on this computer's clipboard.
pub(crate) fn set(text: String) {
    if text.len() > MAX_TEXT {
        return;
    }
    if let Some(tx) = thread().lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        let _ = tx.send(text);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::process::{Child, Command};
    use std::time::Instant;

    fn start_x(display: &str) -> Child {
        let x = Command::new("Xvfb").args([display, "-screen", "0", "640x480x24", "-nolisten", "tcp"]).spawn().expect("Xvfb");
        let socket = format!("/tmp/.X11-unix/X{}", display.trim_start_matches(':'));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !std::path::Path::new(&socket).exists() {
            assert!(Instant::now() < deadline, "Xvfb {display} did not start");
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(300));
        x
    }

    /// SIGTERM, so Xvfb removes its lock file and socket.
    fn stop_x(mut x: Child) {
        let _ = Command::new("kill").args(["-TERM", &x.id().to_string()]).status();
        let _ = x.wait();
    }

    /// Another program on that display owns the clipboard with this text for a few seconds.
    fn copy_elsewhere(display: &str, text: &str) -> Child {
        Command::new("python3")
            .args(["-c", "import sys, tkinter; r = tkinter.Tk(); r.withdraw(); r.clipboard_clear(); r.clipboard_append(sys.argv[1]); r.after(8000, r.destroy); r.mainloop()", text])
            .env("DISPLAY", display)
            .spawn()
            .expect("python3 with tkinter")
    }

    fn paste_elsewhere(display: &str) -> String {
        let out = Command::new("python3")
            .args(["-c", "import tkinter; r = tkinter.Tk(); r.withdraw(); print(r.clipboard_get(), end='')"])
            .env("DISPLAY", display)
            .output()
            .expect("python3 with tkinter");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn expect(rx: &mut broadcast::Receiver<String>, want: &str, within: Duration) {
        let deadline = Instant::now() + within;
        loop {
            match rx.try_recv() {
                Ok(t) if t == want => return,
                Ok(_) | Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
            assert!(Instant::now() < deadline, "the clipboard text {want:?} did not arrive within {within:?}");
        }
    }

    /// The X server goes away and comes back (on GNOME Wayland: Xwayland closing the connection):
    /// clipboard sync works again in both directions without restarting the program.
    /// Needs Xvfb and python3-tk; display RF_CLIP_TEST_DISPLAY (default :97).
    #[test]
    #[ignore]
    fn clipboard_survives_a_lost_x_connection() {
        let display = std::env::var("RF_CLIP_TEST_DISPLAY").unwrap_or_else(|_| ":97".into());
        let x = start_x(&display);
        // Set before the clipboard thread starts.
        std::env::set_var("DISPLAY", &display);
        std::env::remove_var("WAYLAND_DISPLAY");
        let mut rx = subscribe();
        let mut owner = copy_elsewhere(&display, "copied before");
        expect(&mut rx, "copied before", Duration::from_secs(5));
        let _ = owner.kill();

        stop_x(x);
        let _ = owner.wait();
        std::thread::sleep(Duration::from_secs(1));
        let x = start_x(&display);

        let mut owner = copy_elsewhere(&display, "copied after");
        expect(&mut rx, "copied after", Duration::from_secs(20));
        let _ = owner.kill();
        let _ = owner.wait();

        set("sent by a viewer".into());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if paste_elsewhere(&display) == "sent by a viewer" {
                break;
            }
            assert!(Instant::now() < deadline, "the viewer's text did not reach the clipboard");
            std::thread::sleep(Duration::from_millis(200));
        }
        stop_x(x);
        println!("ok: clipboard works again after the X connection was lost");
    }
}
