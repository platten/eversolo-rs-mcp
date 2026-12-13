#!/usr/bin/env bash
# Build the release binary and sign it with Developer ID + hardened runtime.
# The deployed binary needs a stable signing identity so macOS TCC can persist
# its Local Network grant across rebuilds and launch contexts. Plain
# `cargo build --release` stays ad-hoc (fine for dev/test); use this for deploy.
# Linux cross-builds and CI are separate — see docs/http-and-builds.md.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$ROOT"

cargo build --release --locked
./scripts/sign.sh