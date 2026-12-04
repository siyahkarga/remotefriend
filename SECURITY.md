# RemoteFriends Security Notes

## Reporting a vulnerability

Please write to **support@blobidea.com** with the subject “RemoteFriends security” instead of
opening a public issue. Describe what you found, how to reproduce it and which version you used;
do not include passwords, access keys, host secrets, TLS private keys, screenshots or real
personal files. We answer within 7 days, fix confirmed problems as fast as we can and credit you
in the release notes if you like. Security releases are announced in the app itself: every older
version shows a red “security update” notice. Contact details are also published at
<https://blobidea.com/.well-known/security.txt>.

## Threat model

RemoteFriends gives a client that knows the password, and that the host approves, access to the screen, input and file transfer. In practice this is as powerful as sitting at the computer. Don't share the password, don't leave the host running unattended, and don't enable `REMOTE_FRIEND_AUTO_ACCEPT=1` for everyday use.

## Which links are encrypted?

| Path | Encryption | Notes |
|---|---|---|
| Browser → relay → computer (the relay's HTTPS page) | End-to-end (AES-256-GCM) inside HTTPS/TLS | The relay only forwards ciphertext |
| App → relay → computer (`33202`) | End-to-end (AES-256-GCM) inside TLS with the relay's certificate pinned in the app | The relay only forwards ciphertext |
| App → computer on the local network (`33200`) | End-to-end (AES-256-GCM) | Off by default |
| Browser → computer on the local network (`33201`) | Plain HTTP/WebSocket (browsers block WebCrypto on plain http) | Off by default; trusted networks only |

Since v0.7.0 the relay never sees the password, the screen, the input or the files. It still sees
metadata: which computer IDs are used, when, from which IP addresses and how much data flows.

## v0.15.3: disconnect revokes resume tokens, invite links always ask, session bar fix

- Ending a session on purpose (Disconnect on the host or on the viewer) or changing the password
  or removing/downgrading a device immediately revokes its single-use reconnect (resume) token,
  and the browser page clears it on disconnect/reject; previously a disconnected guest could
  reconnect within 10 minutes without approval. Resume tokens are also bound to the viewer's
  install id and expire after 3 minutes.
- Opening an invite link (`#id=...&pw=...`) connects with the link's password only (without
  silently presenting a stored device token), so invite links always prompt for approval on the
  computer. When a known device connects with a password + legacy device token, its true trust
  level ("your device" / "trusted") is now shown instead of "allowed once".
- Session bar buttons (Disconnect, Take back control, etc.) no longer overlap a full-bar drag
  handle that fired `StartDrag` on mouse-down and let the window manager swallow clicks; on
  Wayland, Disconnect and Take back control are no longer dropped during rapid remote clicks.

## v0.15.2: the password stays, trusted devices can't be locked out

- The password **stays the same** by default (before: a new one at every start). A password
  alone never got anyone in: every password login is approved on the computer, so the
  rotation added little and locked out people with a saved password. "At every start" and
  "after every session" remain options.
- The lock for everyone (30 wrong passwords within 10 minutes from anywhere: 5 minutes) no
  longer applies to trusted devices, which log in with a key that can't be guessed; the lock
  on the guessing address itself still applies to everything.
- The relay answers a viewer within 15 s when the computer does not dial back (its link died
  unnoticed) and closes that link; computers send a heartbeat every 10 s and notice a dead link
  after 35 s.

## v0.13.0: managing access keys from the app

The server's owner can list, create, revoke and delete access keys in the app (*Settings →
Server → Manage access keys…*). The request travels inside the TLS link to the relay (its
certificate is pinned) and is accepted only with the owner key, compared in constant time and
rate limited per IP like connection requests. The relay still stores only hashes; the owner's
app remembers the keys it created in `issued_keys.json` (readable only by the user).

## v0.12.0: access keys, built-in server, update notices

- The relay decides with **access keys** which computers may register: one owner key plus a key
  per person with its own computer limit and expiry. Keys are stored on the relay only as
  SHA-256 hashes; revoking, deleting or expiry takes the key's computers offline within 15
  seconds and refuses them from then on. Connecting *to* a computer never needs a key.
- The app has the blobidea relay and the SHA-256 fingerprint of its certificate built in, so
  there is no “trust this server?” question to get wrong; another relay can still be set.
- Twice a day the app asks blobidea.com for the current version (only the request itself; it can
  be turned off) and shows a red notice when the installed version has a known security problem.
- The relay keeps no record of who connects: its logs contain no IP addresses, computer IDs or
  names and stay in RAM; the computer name is not even kept in memory. On disk it stores only
  the computer IDs with their computer keys and access key, the access keys as hashes (free keys
  with the email address they were made for) and the owner's notices (no IPs, no IDs). Abuse
  counters (sign-up codes per address and email, different computers contacted per address) are
  kept in memory only, for 24 hours (since v0.14).
- Updates (since v0.14) are installed only from a manifest signed with the release key
  (Ed25519, kept on the release PC, never on a server); the installer must match the size and
  SHA-256 in that manifest before it runs. A compromised website can therefore not push code.
- The app (client, terminal host, phone page) is open source under the GPL-3.0; the relay is not.

## High-risk issues fixed in v0.5.6

- The password on the browser → VPS path is now forwarded to the host and verified.
- The custom rustls verifier now actually verifies TLS 1.2/1.3 handshake signatures.
- The 9-digit ID alone is no longer enough to register a host; a persistent 256-bit host secret is required.
- The default `1234` password was removed; if no password is given, a random session password is generated.
- WebSocket `Origin` validation was added.
- Limits on message, connection, file size, chunk, concurrent transfer and session counts were added.
- Incoming files are no longer written to predictable `/tmp` names or at arbitrary offsets; sequential chunks, safe names, `.part` files and atomic renames are used.
- The browser password is not stored in `localStorage`.
- On Unix, the host registration secret and settings are written with `0600` permissions and the config directory with `0700`.

## Added in v0.6.2

- Failed-password lockout (on the host, for all paths): 5 failures within 60 s → 1 min lockout, then 2/4/8/16 min on repeat.
  During a lockout the password is not evaluated at all.
- Relay server limit of 12 connection requests per minute per IP (behind nginx, `X-Real-IP` is accepted only
  from the local proxy).
- Automatic HTTPS in the VPS setup (Let's Encrypt; sslip.io if there is no domain): on the browser path the password and
  video no longer travel over the internet in plaintext.
- The TLS key is provided via systemd `LoadCredential=`; the key file does not have to be readable by the service user.
- On Wayland, input goes through the desktop's RemoteDesktop portal (user consent, revocable).
- Keys and mouse buttons still held when a session ends are released on the host automatically.
- Strict CSP (`default-src 'none'`), `X-Frame-Options: DENY`, `Permissions-Policy`.
- Approval prompts go through a single stdin reader (a prompt that times out can't steal the next answer).
- Generated passwords are readable (`abcde-23456`, ~50 bits); with the lockout, online guessing is impractical.
  The password persists in `~/.config/remotefriend/password` (0600); regenerate it with `--new-password`.
- Trusted devices: if the operator approves with **Always allow**, the browser receives a 256-bit token and the host stores only its
  SHA-256 hash (`trusted_devices.json`, 0600). The token does not replace the password; it only skips the approval prompt.
  `--forget-devices` revokes all of them.
- A single-use reconnect token, valid for 10 minutes, for dropped sessions (the password is still required).

## v0.11.0: password policy, remembered passwords, one pointer

- The password changes **when RemoteFriends starts** by default; "after every session" and
  "never" remain options. Approval of new devices is unchanged.
- Viewers remember the last password that worked for a computer: the app in `recents.json`
  (0600), the browser in local storage. A wrong password deletes it. Trusted-device keys are
  still preferred (no password stored at all).
- Wayland: the pointer is left out of the picture when the desktop allows it, so viewers show
  only their own pointer. Windows: the pointer is placed in physical pixels (correct on scaled
  and secondary monitors).

## v0.10.0: direct connections, downloads, safe view

- **Direct (peer-to-peer) path**: a WebRTC data channel (ICE, DTLS 1.2, SCTP; `str0m` with
  pure-Rust crypto on the computer, the browser's own WebRTC on phones). The offer/answer —
  including the DTLS fingerprints — travels inside the end-to-end encrypted session, so the relay
  can't redirect it. Our AES-256-GCM encryption still applies on top, with separate keys derived
  in the same handshake. Trade-off: the two devices see each other's IP addresses; the setting
  *Direct connections* turns it off. The relay's STUN service (UDP 3478) only reflects the sender's
  address and is rate limited per IP.
- **Downloads**: a viewer allowed to use files can list folders (hidden files are left out) and
  download files the logged-in user can read; the computer shows who downloads what. Uploads keep
  their real file name (`Downloads/RemoteFriend`, numbered on conflict) and can be canceled
  (the partial file is deleted).
- **Safe view** (default) hides RemoteFriends and blacks out windows of private apps in the picture
  (Windows, macOS, X11 — Wayland gives no window positions). It is a privacy aid, not a security
  boundary: a viewer with mouse and keyboard can still open those apps' data in other ways.

## v0.9.0: rotating password, trusted-device keys, session control

- **The password changes after every session** that used it (immediately after a goodbye, otherwise
  after a 60 s grace for reconnects) and at every start; it can be kept fixed in Settings.
- **Trusted devices log in without the password**: on "Always allow" the device receives a
  random 256-bit token; the computer stores its SHA-256 and `PBKDF2(token, salt)`
  (`trusted_devices.json`, 0600). The viewer names its device id, the computer answers with that
  device's salt, and the normal handshake runs with the stored key — still end-to-end, the relay
  learns nothing. Devices can be removed individually. The app keeps its tokens in
  `recents.json` (0600), the browser in local storage.
- **Switching sides** uses a one-time grant: valid for 3 minutes, consumed by the first login,
  never written to disk.
- The computer's user sees every session and can disconnect it, pause all input ("Take back
  control") or turn off mouse/keyboard, sound, files and clipboard per viewer; the viewer is told.
- While a session runs in the safe view, the RemoteFriends window stays open for the computer's
  user but is kept out of the picture: excluded from screen capture (Windows, macOS) and blacked
  out by the host (macOS, X11). On Wayland the window can't be hidden (the password shows as
  dots, viewers can't use it). Closing it asks first, and closing it tells every viewer that
  RemoteFriends was closed (viewers also end a session after 15 s of silence while their page is
  shown; time a phone spends in another app or a file picker doesn't count).
- The session bar's Wayland helper (`remotefriend --session-bar`) only shows what the app sends
  it; the app runs its clicks only when no viewer clicked just before.
- **File access by trust.** Up to 0.14.1 every viewer with the Files permission could
  browse and download any file the user can read (including ~/.ssh). Now a viewer allowed once
  reaches only the shared folder (Downloads/RemoteFriend); a trusted device reaches the user's
  folder and data disks (Linux /media, /run/media, /mnt; macOS /Volumes; Windows drives) without
  system folders (Windows, Program Files, ProgramData, other users' profiles, AppData, macOS
  ~/Library), hidden files and dot folders, and only after the computer's user agrees once per
  session; the owner's own devices reach everything. Every path is resolved (symbolic links
  included) and checked on the host for listing, downloading and as the destination of uploads;
  a refused or unanswered question means the shared folder only. Each received or taken file is
  listed in the session's row and announced on the desktop.
- **Viewers can't use RemoteFriends itself** in either view (only the owner's own devices may):
  the app drops clicks and keys that arrive right after a viewer's (0.7 s), so a viewer can't
  change settings, widen its own access or trust its device, even by clicking blindly.
- **The local user comes first:** when the pointer moves without us (Windows, macOS, X11),
  viewers' input waits for 1.5 s and buttons they hold are released.
- The History page shows where a visitor connected from only shortened (83.135.•••.•••) unless
  the user asks for the full address; the host learns that address anyway (TCP / direct link).
- Dead connections are detected: TCP keepalive on every link, relay heartbeat echoes (a computer
  reconnects after 70 s without an answer), a 90 s idle limit on relayed sessions and a 45 s idle
  limit on sessions (viewers ping every 2 s). Per-IP limits on the relay were raised (64 open
  connections, 30 requests per minute) because a household shares one address.

## v0.8.0: sound

The computer's sound travels inside the same end-to-end encrypted channel as the picture
(message kind 2 in the browser protocol, `Packet::Audio` natively). It is recorded only while a
connected viewer has sound turned on and stops a few seconds after the last listener leaves; it
records the system output (what the speakers play), never a microphone. The unencrypted
local-network page gets no sound.

## v0.7.0: end-to-end encryption and a locked-down server

- **End-to-end encryption** between the viewer (browser or app) and the shared computer:
  ECDH P-256 key exchange, keys derived with HKDF-SHA256 from the shared secret salted with
  PBKDF2-SHA256(password, random salt, 300,000 iterations); both sides prove the password with
  HMAC-SHA256 over the handshake transcript; then AES-256-GCM with per-direction counter nonces
  (replayed, reordered or modified messages are rejected). Implementation:
  `crates/common/src/e2e.rs` (Rust) and `crates/common/src/webapp.html` (WebCrypto).
- The password is **never sent to the relay**. A relay that tampers with the handshake cannot read
  or inject anything; at most it can try to guess the password offline at PBKDF2 cost
  (~2^50 guesses x 300k iterations for a generated password).
- **Server key**: the relay only lets computers that know its registration key register new IDs, so
  strangers cannot use your VPS. Computers that were already registered keep working with their
  host secret.
- Per-IP limits on the relay (open connections, requests per minute) and in nginx (requests/s,
  concurrent connections).
- **Local network access is off by default** (listeners bind to 127.0.0.1); it can be enabled in
  the app. The native protocol is end-to-end encrypted on the local network as well.
- Releases publish `SHA256SUMS.txt` (blobidea.com download page); `setup-vps.sh` refuses a server binary that does not match.
- `deploy/harden-vps.sh`: unattended security updates, fail2ban for SSH, and key-only SSH when a key
  is installed.

Remaining limits: the relay still learns metadata (which IDs connect, when, from which IP, and how
much data); the local-network browser page over plain http (only if you enable local network
access) is not encrypted; there has been no independent security audit.

## Using it safely

- Keep local network access off unless you need it; never forward ports `33200` and `33201` to the internet.
- Treat your access key like a password; if it leaks, ask the server owner to revoke it and get a new one.
- Remove trusted devices you no longer use (*Settings → Security*).
- Keep RemoteFriends up to date; a red notice in the app means a security fix.
- If `~/.config/remotefriend/host_secret` is lost, the same ID cannot register again; the server
  owner has to remove the old entry.

## Known remaining risks

- While a connection is open, the relay necessarily knows the IP addresses and IDs involved (in
  memory, not logged).
- There has been no independent security audit yet.
- The local-network browser page (plain http, only when local network access is enabled) is not encrypted.
- A malicious relay can try passwords offline against one recorded handshake; the generated password
  (~50 bits) and PBKDF2 with 300,000 iterations make that expensive, but a weak custom password would not.
- The lockout applies to the whole host: someone who knows the ID can deliberately make failed attempts and briefly lock out
  the legitimate user (denial of service). This is a deliberate trade-off against guessing attacks.
- Screen capture, input injection and file transfer run with the privileges of the OS user.
- On Windows, sensitive file permissions are not enforced with exact Unix `0600` semantics; the NTFS ACLs of the user profile must be kept intact.

When reporting a vulnerability, do not include passwords, host secrets, TLS private keys, screenshots or real personal files.
