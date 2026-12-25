#!/usr/bin/env bash
# CI on a real Mac: do the permissions survive an update?
#   packaging/macos/test-permissions.sh <RemoteFriend.app> <work dir>
# Signs two "versions" of the app with a throwaway certificate, allows the first one like System
# Settings does, replaces it with the second one and asks macOS what the app may do. The same with
# ad-hoc signatures (up to 0.15.7), where the update must lose the permissions. Writes to the
# system's permission database, so only on a throwaway machine (GitHub's runners allow it).
set -euo pipefail
SRC="$1"; WORK="$2"
ID=io.remotefriend.app
APP=/Applications/RemoteFriend.app
DB="/Library/Application Support/com.apple.TCC/TCC.db"
HERE="$(cd "$(dirname "$0")" && pwd)"
SSL="$(brew --prefix openssl@3)/bin/openssl"
mkdir -p "$WORK/home/.config/remotefriend"
echo '{"welcome_done":true,"nickname_asked":true}' > "$WORK/home/.config/remotefriend/settings.json"
echo '{"server":"","fp":"","no_server":true}' > "$WORK/home/.config/remotefriend/rendezvous.json"
FAILS=0
why() { # what macOS's permission service says about the app
  log show --last 40s --info --debug --predicate 'process == "tccd"' 2>/dev/null | grep -F "$ID" |
    grep -E 'staticCode|matchesCodeRequirement|AUTHREQ_SUBJECT|Failed|Handling|Update Access|TCCDBundle' | cut -c 90-420 | tail -25 || true
}
check() { # what got expected
  if [ "$2" = "$3" ]; then echo "PASS  $1: $2"; else echo "FAIL  $1: $2 (expected $3)"; FAILS=$((FAILS + 1)); why; fi
}

version() { # out-dir version
  rm -rf "$1"; mkdir -p "$1"; ditto "$SRC" "$1/RemoteFriend.app"
  /usr/libexec/PlistBuddy -c "Set :CFBundleVersion $2" -c "Set :CFBundleShortVersionString $2" "$1/RemoteFriend.app/Contents/Info.plist"
  bash "$HERE/sign.sh" "$ID" "$1/RemoteFriend.app"
}
install() { rm -rf "$APP"; ditto "$1/RemoteFriend.app" "$APP"; }
allow() { # what System Settings stores: the service, the app and its signature's requirement
  codesign -d -r- "$APP" 2>/dev/null | sed -n 's/^.*designated => //p' > "$WORK/req.txt"
  csreq -r "$WORK/req.txt" -b "$WORK/req.bin"
  local hex; hex="$(xxd -p "$WORK/req.bin" | tr -d '\n')"
  for service in kTCCServiceScreenCapture kTCCServiceAccessibility; do
    sudo sqlite3 "$DB" "INSERT OR REPLACE INTO access (service, client, client_type, auth_value, auth_reason, auth_version, csreq, indirect_object_identifier, flags) VALUES ('$service', '$ID', 0, 2, 4, 1, X'$hex', 'UNUSED', 0);"
  done
  sudo killall tccd 2>/dev/null || true; killall tccd 2>/dev/null || true; sleep 2
}
asks() { # what macOS tells the app
  rm -f "$WORK/out.log" "$WORK/err.log" # "open" appends
  open -n --env HOME="$WORK/home" --env RUST_LOG=info --env RF_NO_SOUNDS=1 --env RF_HTTP_PORT=43301 --env RF_NATIVE_PORT=43300 \
    --stdout "$WORK/out.log" --stderr "$WORK/err.log" "$APP"
  local line=""
  for _ in $(seq 40); do
    line="$(cat "$WORK/out.log" "$WORK/err.log" 2>/dev/null | sed -n 's/.*macOS permissions: //p' | head -1)"
    [ -n "$line" ] && break
    sleep 0.5
  done
  pkill -f "$APP/Contents/MacOS/remotefriend" || true
  sleep 1
  echo "${line:-no answer}"
}
YES="screen true, mouse and keyboard true"; NO="screen false, mouse and keyboard false"

echo "== a throwaway certificate"
(umask 077; "$SSL" req -x509 -newkey rsa:2048 -sha256 -days 2 -nodes -keyout "$WORK/k.pem" -out "$WORK/c.pem" -subj "/CN=RemoteFriends CI throwaway" \
  -addext "basicConstraints=critical,CA:false" -addext "keyUsage=critical,digitalSignature" -addext "extendedKeyUsage=critical,codeSigning" 2>/dev/null
"$SSL" pkcs12 -export -inkey "$WORK/k.pem" -in "$WORK/c.pem" -keypbe PBE-SHA1-3DES -certpbe PBE-SHA1-3DES -macalg sha1 -passout pass:throwaway -out "$WORK/t.p12")
export MACOS_SIGN_PASSWORD=throwaway
MACOS_SIGN_P12="$(base64 < "$WORK/t.p12" | tr -d '\n')" version "$WORK/cert1" 9.0.1
MACOS_SIGN_P12="$(base64 < "$WORK/t.p12" | tr -d '\n')" version "$WORK/cert2" 9.0.2
MACOS_SIGN_P12="" version "$WORK/adhoc1" 9.0.1
MACOS_SIGN_P12="" version "$WORK/adhoc2" 9.0.2

echo "== signed with the certificate"
install "$WORK/cert1"
check "nothing allowed yet" "$(asks)" "$NO"
allow
check "allowed" "$(asks)" "$YES"
install "$WORK/cert2"
check "after an update" "$(asks)" "$YES"

echo "== ad-hoc signatures"
install "$WORK/adhoc1"
allow
check "allowed" "$(asks)" "$YES"
install "$WORK/adhoc2"
check "after an update the old permission is refused" "$(asks)" "$NO"
rows() { sudo sqlite3 "$DB" "SELECT count(*) FROM access WHERE client = '$ID';"; }
check "the old entries are still listed" "$(rows)" 2
# What the app's Allow button does first.
tccutil reset ScreenCapture "$ID"
tccutil reset Accessibility "$ID"
check "Allow removes them" "$(rows)" 0
rm -rf "$APP"
echo "$FAILS failure(s)"
[ "$FAILS" = 0 ]
