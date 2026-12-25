#!/usr/bin/env python3
"""End-to-end check on a real Mac (CI): somebody connects and types.

    packaging/macos/test-typing.py <RemoteFriend.app> <work dir>

Starts the app with its own settings folder, opens its page in Chrome like a phone would, connects,
types into TextEdit through the session, saves with Cmd+S and compares the file. Up to 0.15.7 the
app crashed at the first letter. Needs `pip install selenium`, Chrome, and a machine where the
terminal may record the screen and control the computer (GitHub's macOS runners may).
"""
import os, subprocess, sys, time
from pathlib import Path

from selenium import webdriver
from selenium.webdriver.common.by import By

app, work = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
config = work / "home/.config/remotefriend"
config.mkdir(parents=True, exist_ok=True)
(config / "settings.json").write_text('{"welcome_done":true,"nickname":"CI","nickname_asked":true,"lan":true,"full_view":true}')
(config / "rendezvous.json").write_text('{"server":"","fp":"","no_server":true}')
note = work / "typed.txt"
note.write_text("")
PORT, PASSWORD = 43201, "ci-only-password"


def sh(*args):
    return subprocess.run(args, capture_output=True, text=True).stdout.strip()


for key in ("NSAutomaticSpellingCorrectionEnabled", "NSAutomaticCapitalizationEnabled", "NSAutomaticPeriodSubstitutionEnabled"):
    sh("defaults", "write", "-g", key, "-bool", "false")
log = open(work / "app.log", "w")
env = {"HOME": str(work / "home"), "PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "USER": os.environ.get("USER", "runner"),
       "TMPDIR": os.environ.get("TMPDIR", "/tmp"), "RUST_LOG": "info", "RF_NO_SOUNDS": "1", "RF_HTTP_PORT": str(PORT), "RF_NATIVE_PORT": "43200",
       "RF_WEB_BIND": "127.0.0.1", "RF_NATIVE_BIND": "127.0.0.1", "REMOTE_FRIEND_PASS": PASSWORD, "REMOTE_FRIEND_AUTO_ACCEPT": "1"}
host = subprocess.Popen([str(app / "Contents/MacOS/remotefriend")], env=env, stdout=log, stderr=log)
opts = webdriver.ChromeOptions()
opts.add_argument("--headless=new")
opts.add_argument("--window-size=1200,800")
browser = None
failures = []


def check(what, ok, detail=""):
    print(f"{'PASS' if ok else 'FAIL'}  {what}{'  ' + str(detail) if detail != '' else ''}", flush=True)
    if not ok:
        failures.append(what)


def wait(what, test, seconds=30):
    end = time.time() + seconds
    while time.time() < end:
        try:
            if test():
                return True
        except Exception:
            pass
        time.sleep(0.25)
    check(what, False, "timed out")
    return False


def key(k, down):
    browser.execute_script("send({t:'key', code:arguments[0], down:arguments[1]})", k, down)
    time.sleep(0.03)


def tap(k, *held):
    for h in held:
        key(h, True)
    key(k, True)
    key(k, False)
    for h in reversed(held):
        key(h, False)


def type_text(text):
    for c in text:
        tap(c, *(["Shift"] if c.isupper() else []))


try:
    browser = webdriver.Chrome(options=opts)

    def page_up():
        browser.get(f"http://127.0.0.1:{PORT}/")
        return browser.execute_script("return role") == "host"

    wait("the app's page opens", page_up)
    browser.find_element(By.ID, "pw").send_keys(PASSWORD)
    browser.find_element(By.ID, "connectBtn").click()
    check("connected", wait("connect", lambda: browser.execute_script("return connected")))
    check("the computer has a name", "CI" in (browser.execute_script("return hostName") or ""), browser.execute_script("return hostName"))
    check("a picture arrives", wait("picture", lambda: browser.execute_script("return canvas.width > 400")),
          browser.execute_script("return canvas.width + 'x' + canvas.height"))
    subprocess.run(["open", "-a", "TextEdit", str(note)])
    time.sleep(6)
    subprocess.run(["open", "-a", "TextEdit"])
    time.sleep(1)
    type_text("aZ zebra 17")
    time.sleep(1.5)
    check("the app survives typing", host.poll() is None, f"exit code {host.poll()}" if host.poll() is not None else "")
    if host.poll() is None:
        # Keys the US layout has elsewhere or not at all, and text with lines from the phone keyboard.
        tap("/")
        tap("/", "Shift")
        tap("ş")
        tap("€")
        tap("Enter")
        browser.execute_script("send({t:'text', s:'one\\ntwo ğ'})")
        time.sleep(0.6)
        tap("s", "Meta")
        time.sleep(2.5)
        want, got = "aZ zebra 17//ş€\none\ntwo ğ", note.read_text()
        check("the text arrives as typed", got == want, repr(got))
        # The remote Mac's clipboard shortcuts.
        tap("a", "Meta")
        tap("c", "Meta")
        time.sleep(1)
        got = subprocess.run(["pbpaste"], capture_output=True, text=True, env={**os.environ, "LANG": "en_US.UTF-8"}).stdout
        check("Cmd+A, Cmd+C", got == want, repr(got))
        # Held keys and quick typing for a while: no crash, nothing stuck.
        tap("ArrowRight", "Meta")
        for _ in range(12):
            type_text("The quick fox ")
        time.sleep(1.5)
        tap("s", "Meta")
        time.sleep(2.5)
        got = note.read_text()
        check("long typing", got.endswith("The quick fox " * 12), len(got))
        check("still running", host.poll() is None)
    browser.save_screenshot(str(work / "viewer.png"))
finally:
    sh("screencapture", "-x", str(work / "mac.png"))
    if browser:
        browser.quit()
    host.terminate()
    sh("osascript", "-e", 'quit app "TextEdit"')
    log.close()
    print("--- app log ---\n" + "\n".join((work / "app.log").read_text().splitlines()[-40:]))
print(f"{len(failures)} failure(s)")
sys.exit(1 if failures else 0)
