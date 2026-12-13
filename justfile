# justfile — Eversolo MCP build tasks.
#
# Bare `cargo build` produces the standard ad-hoc-signed binary (fine for dev
# and tests). The deployed binary must carry a stable Developer ID identity so
# macOS TCC can persist its Local Network grant across rebuilds and launch
# contexts; use `just release` to build and sign in one step.

# Build the release binary and sign it (Developer ID + hardened runtime).
release:
	./scripts/build.sh

# Re-sign the current release binary after a plain `cargo build --release`.
sign:
	./scripts/sign.sh