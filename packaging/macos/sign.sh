#!/usr/bin/env bash
# Signs macOS programs:  packaging/macos/sign.sh <identifier> <app or program>...
#
# macOS ties the Screen Recording and Accessibility permissions to the signature. With the
# release certificate every version satisfies the same requirement ("this identifier, signed with
# this certificate"), so the permissions stay after an update. An ad-hoc signature names the
# exact build instead: after each update macOS refuses the old permissions although System
# Settings shows them switched on.
#
#   MACOS_SIGN_P12       the certificate with its key (PKCS#12, base64); empty: ad-hoc signature
#   MACOS_SIGN_PASSWORD  its password
# The certificate is self-made (deploy/make-mac-signing-key.sh in the private repository): it
# keeps permissions, but only a paid Apple Developer ID would remove the "unknown developer"
# question at the first start.
set -euo pipefail
ID="$1"
shift

if [ -z "${MACOS_SIGN_P12:-}" ]; then
  echo "No release certificate: ad-hoc signature (macOS asks for the permissions again after an update)."
  for target in "$@"; do codesign --force --deep --identifier "$ID" --sign - "$target"; done
  exit 0
fi

WORK="$(mktemp -d)"
KEYCHAIN="$WORK/sign.keychain-db"
KEYCHAIN_PASSWORD="$(openssl rand -hex 16)"
trap 'security delete-keychain "$KEYCHAIN" 2>/dev/null || true; rm -rf "$WORK"' EXIT
(umask 077 && printf '%s' "$MACOS_SIGN_P12" | base64 --decode > "$WORK/sign.p12")
security create-keychain -p "$KEYCHAIN_PASSWORD" "$KEYCHAIN"
security unlock-keychain -p "$KEYCHAIN_PASSWORD" "$KEYCHAIN"
security import "$WORK/sign.p12" -k "$KEYCHAIN" -P "${MACOS_SIGN_PASSWORD:-}" -T /usr/bin/codesign >/dev/null
security set-key-partition-list -S apple-tool:,apple: -s -k "$KEYCHAIN_PASSWORD" "$KEYCHAIN" >/dev/null
# codesign finds the certificate only in a keychain of the search list.
OLD_LIST=()
while IFS= read -r line; do OLD_LIST+=("$line"); done < <(security list-keychains -d user | sed -e 's/^ *"//' -e 's/"$//')
security list-keychains -d user -s "$KEYCHAIN" ${OLD_LIST[@]+"${OLD_LIST[@]}"}
HASH="$(security find-certificate -a -Z "$KEYCHAIN" | sed -n 's/^SHA-1 hash: //p' | head -1)"
test -n "$HASH"

for target in "$@"; do
  # The requirement is spelled out, so it can't change with the tools that sign.
  codesign --force --deep --timestamp=none --identifier "$ID" --keychain "$KEYCHAIN" --sign "$HASH" \
    --requirements "=designated => identifier \"$ID\" and certificate leaf = H\"$HASH\"" "$target"
  codesign --verify --deep --strict --verbose=2 "$target"
  codesign --display --requirements - "$target"
done
security list-keychains -d user -s ${OLD_LIST[@]+"${OLD_LIST[@]}"}
