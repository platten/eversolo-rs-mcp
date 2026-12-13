#!/usr/bin/env bash
# Sign the release binary with a Developer ID identity + hardened runtime so
# macOS TCC gives it a stable identity (fixed identifier + team id) and its
# Local Network grant persists across rebuilds and launch contexts. Bare
# `cargo build` leaves the binary ad-hoc signed; run this (or `just release`)
# before deploying.
#
# Usage: scripts/sign.sh [path-to-binary]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
BIN="${1:-$TARGET_DIR/release/eversolo-rs-mcp}"

# TCC keys its Local Network grant on the signing identifier + team, so pin a
# fixed identifier instead of letting codesign derive one from the file name.
IDENTIFIER="com.platten.eversolo-rs-mcp"

# Resolve the signing identity: SIGN_IDENTITY override, else the single valid
# "Developer ID Application" identity in the keychain. Ambiguity fails closed.
if [[ -n "${SIGN_IDENTITY:-}" ]]; then
  IDENTITY="$SIGN_IDENTITY"
else
  MAPFILE="$(mktemp)"
  trap 'rm -f "$MAPFILE"' EXIT
  security find-identity -v -p codesigning \
    | sed -n 's/.*"\(Developer ID Application:[^"]*\)".*/\1/p' > "$MAPFILE"
  COUNT="$(wc -l < "$MAPFILE" | tr -d ' ')"
  if [[ "$COUNT" -eq 0 ]]; then
    echo "error: no 'Developer ID Application' identity in keychain; set SIGN_IDENTITY" >&2
    exit 1
  fi
  if [[ "$COUNT" -gt 1 ]]; then
    echo "error: multiple 'Developer ID Application' identities; set SIGN_IDENTITY to pick one:" >&2
    cat "$MAPFILE" >&2
    exit 1
  fi
  IDENTITY="$(cat "$MAPFILE")"
fi
rm -f "$MAPFILE"; trap - EXIT

if [[ ! -f "$BIN" ]]; then
  echo "error: binary not found: $BIN (run cargo build --release first)" >&2
  exit 1
fi

codesign --force --sign "$IDENTITY" --identifier "$IDENTIFIER" \
  --options runtime --timestamp "$BIN"
codesign --verify --strict --verbose=2 "$BIN"

# Prove the signed attributes TCC and the hardened runtime depend on.
DETAILS="$(codesign -dvv "$BIN" 2>&1)"
grep -q '^Authority=Developer ID Application' <<< "$DETAILS" \
  || { echo "error: signed by a non-Developer ID authority" >&2; exit 1; }
grep -q '^Runtime Version=' <<< "$DETAILS" \
  || { echo "error: hardened runtime not enabled" >&2; exit 1; }
grep -q '^Timestamp=' <<< "$DETAILS" \
  || { echo "error: secure timestamp missing" >&2; exit 1; }
grep -q "^Identifier=$IDENTIFIER\$" <<< "$DETAILS" \
  || { echo "error: unexpected identifier" >&2; exit 1; }

echo "signed OK: $BIN  [$IDENTITY]"