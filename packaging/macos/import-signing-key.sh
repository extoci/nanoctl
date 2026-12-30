#!/bin/sh
# Give this CI Mac the key that signs releases. macOS ties Screen Recording and Accessibility to
# the certificate, so every release has to use the same one or people must allow nanoctl again.
#
# Needs MACOS_SIGNING_P12 (base64) and MACOS_SIGNING_PASSWORD. Tells later steps about the
# identity through GITHUB_ENV.
set -eu
if [ -z "$MACOS_SIGNING_P12" ] && [ "$GITHUB_EVENT_NAME" = pull_request ]; then
  # Forks and Dependabot cannot read secrets. Nothing they build is released.
  printf 'No signing key here. This build is signed for itself only.\n'
  exit 0
fi
here=$(CDPATH='' cd -- "$(dirname "$0")" && pwd)
folder=$(mktemp -d)
trap 'rm -f "$folder/key.p12"' EXIT
keychain="$folder/signing.keychain-db"
password=$(uuidgen)

(umask 077; printf '%s' "$MACOS_SIGNING_P12" | base64 -D >"$folder/key.p12")
security create-keychain -p "$password" "$keychain"
security set-keychain-settings -lut 21600 "$keychain"
security unlock-keychain -p "$password" "$keychain"
security import "$folder/key.p12" -k "$keychain" -f pkcs12 -P "$MACOS_SIGNING_PASSWORD" \
  -T /usr/bin/codesign >/dev/null
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$password" \
  "$keychain" >/dev/null
# codesign only looks in the search list.
# shellcheck disable=SC2046
security list-keychains -d user -s "$keychain" $(security list-keychains -d user | tr -d '"')

identity=$(openssl x509 -in "$here/signing-certificate.pem" -noout -fingerprint -sha1 |
  sed 's/.*=//; s/://g')
security find-identity -p codesigning "$keychain" | grep -q "$identity" || {
  printf 'The signing key does not belong to signing-certificate.pem.\n' >&2
  exit 1
}
printf 'NANOCTL_MACOS_SIGN_IDENTITY=%s\n' "$identity" >>"$GITHUB_ENV"
