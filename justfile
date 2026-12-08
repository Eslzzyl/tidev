# tidev developer tasks. Run `just --list` to see everything.

[windows]
set shell := ["powershell", "-NoProfile", "-Command"]

# ── Install ──────────────────────────────────────────────────────────

# Install web frontend dependencies with pnpm
[group("Install")]
setup:
    pnpm --dir web install --frozen-lockfile

# Install the tidev binary; FEATURES selects frontends (default: all)
[group("Install")]
install features="tui web acp":
    cargo install --path . --locked --no-default-features --features "{{ features }}"

# Install the tidev binary without any frontend (pure CLI)
[group("Install")]
install-cli:
    cargo install --path . --locked --no-default-features

# ── Build ────────────────────────────────────────────────────────────

# Cargo build; extra args pass through, e.g. `just build --release`
[group("Build")]
build *ARGS:
    cargo build {{ ARGS }}

# Release build (build.rs also runs the web frontend build)
[group("Build")]
release:
    cargo build --release

# ── Verify ───────────────────────────────────────────────────────────

# Workspace-wide cargo check
[group("Verify")]
check:
    cargo check --workspace

# Feature-matrix check of the root binary (every frontend toggle)
[group("Verify")]
check-matrix: _check-default _check-none _check-tui _check-web _check-acp

[private]
_check-default:
    cargo check -p tidev

[private]
_check-none:
    cargo check -p tidev --no-default-features

[private]
_check-tui:
    cargo check -p tidev --no-default-features --features tui

[private]
_check-web:
    cargo check -p tidev --no-default-features --features web

[private]
_check-acp:
    cargo check -p tidev --no-default-features --features acp

# Format Rust code and the web frontend
[group("Verify")]
fmt: _fmt-rust _fmt-web

[private]
_fmt-rust:
    cargo fmt

[private]
_fmt-web:
    pnpm --dir web format

# Clippy over the whole workspace, warnings as errors
[group("Verify")]
lint:
    cargo clippy --workspace -- -D warnings

# Test one crate, e.g. `just test tidev-tools`
[group("Verify")]
test crate:
    cargo test -p {{ crate }}

# Full workspace test suite, all targets
[group("Verify")]
test-all:
    cargo test --workspace --all-targets

# ── Run ──────────────────────────────────────────────────────────────

# Run the binary, e.g. `just run info`
[group("Run")]
run *ARGS:
    cargo run -- {{ ARGS }}

# Launch the TUI
[group("Run")]
run-tui:
    cargo run -- tui

# Launch the Web frontend server
[group("Run")]
run-web:
    cargo run -- web

# Launch the ACP agent
[group("Run")]
run-acp:
    cargo run -- acp

# ── Web frontend ─────────────────────────────────────────────────────

# Vite dev server (port 5173, /api proxied to the Rust server)
[group("Web")]
web-dev:
    pnpm --dir web dev

# Type-check and build the web frontend only
[group("Web")]
web-build:
    pnpm --dir web build

# Lint the web frontend
[group("Web")]
web-lint:
    pnpm --dir web lint

# Run web frontend tests
[group("Web")]
web-test:
    pnpm --dir web test

# ── Housekeeping ─────────────────────────────────────────────────────

# Remove cargo artifacts and web build outputs
[group("Housekeeping")]
clean:
    cargo clean
    {{ if os_family() == "windows" { "if (Test-Path web/dist) { Remove-Item -Recurse -Force web/dist }; if (Test-Path crates/tidev-web/web-dist) { Remove-Item -Recurse -Force crates/tidev-web/web-dist }" } else { "rm -rf web/dist crates/tidev-web/web-dist" } }}
