#!/usr/bin/env bash
# Sign a macOS release binary with the stable Cortex code signing identity.
#
# Keychain gives a stored item only to the applications on the access list of
# that item, and it identifies an application by its designated requirement.
# An unsigned or ad hoc signed binary has a requirement that is the hash of the
# binary. Each release is then a new application for Keychain, and macOS asks
# for the login keychain password again for each saved item. A binary signed
# with the same identity keeps the same requirement in every release, so the
# "Always Allow" answer stays valid after an update.
set -euo pipefail

IDENTIFIER="com.asodya.cortex.cli"

if [[ $# -ne 1 ]]; then
  echo "Usage: sign-macos.sh BINARY" >&2
  exit 2
fi
binary="$1"
if [[ "$(uname -s)" != Darwin ]]; then
  echo "Code signing runs only on macOS." >&2
  exit 1
fi
if [[ -L "$binary" || ! -f "$binary" ]]; then
  echo "The binary to sign must be a regular file." >&2
  exit 1
fi
if [[ -z "${MACOS_SIGNING_P12:-}" || -z "${MACOS_SIGNING_P12_PASSWORD:-}" ]]; then
  echo "MACOS_SIGNING_P12 and MACOS_SIGNING_P12_PASSWORD are required to sign the macOS release." >&2
  exit 1
fi

work="$(mktemp -d)"
keychain="$work/cortex-signing.keychain-db"
keychain_password="$(openssl rand -hex 24)"
cleanup() {
  security delete-keychain "$keychain" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

printf '%s' "$MACOS_SIGNING_P12" | base64 --decode > "$work/identity.p12"
security create-keychain -p "$keychain_password" "$keychain"
security set-keychain-settings -lut 900 "$keychain"
security unlock-keychain -p "$keychain_password" "$keychain"
security import "$work/identity.p12" -k "$keychain" -P "$MACOS_SIGNING_P12_PASSWORD" \
  -T /usr/bin/codesign >/dev/null
rm -f "$work/identity.p12"
security set-key-partition-list -S apple-tool:,apple:,codesign: -s \
  -k "$keychain_password" "$keychain" >/dev/null
# codesign finds the identity only in a keychain on the user search list.
existing_keychains=()
while IFS= read -r line; do
  line="${line#"${line%%[![:space:]]*}"}"
  line="${line#\"}"
  existing_keychains+=("${line%\"}")
done < <(security list-keychains -d user)
security list-keychains -d user -s "$keychain" "${existing_keychains[@]}"

hashes="$(security find-certificate -a -Z "$keychain" | awk '/^SHA-1 hash:/ { print $3 }')"
if [[ -z "$hashes" || "$hashes" == *$'\n'* ]]; then
  echo "The signing identity must contain exactly one certificate." >&2
  exit 1
fi

is_developer_id=0
cert_info="$(security find-certificate -p -Z "$keychain" | openssl x509 -noout -issuer -subject 2>/dev/null || true)"
if [[ "$cert_info" == *"Apple Worldwide Developer Relations"* || "$cert_info" == *"Developer ID Application"* ]]; then
  is_developer_id=1
fi

if [[ "$is_developer_id" -eq 1 ]]; then
  codesign --force --sign "$hashes" --keychain "$keychain" \
    --identifier "$IDENTIFIER" --options runtime --timestamp "$binary"
else
  codesign --force --sign "$hashes" --keychain "$keychain" \
    --identifier "$IDENTIFIER" --timestamp=none "$binary"
fi
codesign --verify --strict "$binary"

# The requirement must name the identifier and a trusted anchor or certificate,
# never the hash of this one binary.
requirement="$(codesign --display --requirements - "$binary" 2>&1 | tr '[:upper:]' '[:lower:]')"
hash_lower="$(printf '%s' "$hashes" | tr '[:upper:]' '[:lower:]')"
if [[ "$is_developer_id" -eq 1 ]]; then
  if [[ "$requirement" == *cdhash* || "$requirement" != *"identifier \"$IDENTIFIER\""* || "$requirement" != *"anchor apple generic"* ]]; then
    echo "The Developer ID signed binary does not have a stable anchored requirement:" >&2
    printf '%s\n' "$requirement" >&2
    exit 1
  fi
elif [[ "$requirement" == *cdhash* || "$requirement" != *"identifier \"$IDENTIFIER\""* || "$requirement" != *"$hash_lower"* ]]; then
  echo "The signed binary does not have a stable designated requirement:" >&2
  printf '%s\n' "$requirement" >&2
  exit 1
fi
printf '%s\n' "$requirement" | grep 'designated'
