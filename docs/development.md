# Development Guide

## Prerequisites

1. **Rust 1.101.0** (auto-selected via `rust-toolchain.toml`):
   ```bash
   rustup toolchain install 1.101.0 --component rustfmt --component clippy
   ```
2. **Native `comic-sol` binary** matching `ENGINE_COMMIT` (`407bf3aef08b34c2cb6c2fc866b8982658558de1`):
   - Set `COMIC_SOL_BIN=/absolute/path/to/comic-sol` or install `comic-sol` on `PATH`.
3. **Node.js 22+** (required only for browser JS module tests and Playwright E2E).

## Common Commands

```bash
# Format & lint
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings

# Run all Rust unit, API, DB-compat, provider, and browser-module tests
COMIC_SOL_BIN=/path/to/comic-sol cargo test --workspace --all-features --locked

# Build optimized release binary
cargo build --workspace --release --locked

# Run Studio locally on loopback
COMIC_SOL_BIN=/path/to/comic-sol ./target/release/comicsol-studio \
  --data-root /tmp/comicsol-dev-data --port 8766

# Run headless Chromium Playwright E2E suite
COMIC_SOL_BIN=/path/to/comic-sol node tests/e2e/browser_e2e.mjs

# Record & build GitHub Pages preview locally (zero Python)
COMIC_SOL_BIN=/path/to/comic-sol ./target/release/comicsol-studio pages-record --sample pages/sample --out recording
./target/release/comicsol-studio pages-build --recording recording --out _site/comicsol-studio --base /comicsol-studio/

# Build public Cloudflare Pages landing only
./target/release/comicsol-studio build-landing --out public_site --studio-origin https://studio.comicsol.com
```

## Resource-Constrained Builds

On low-RAM hosts, limit parallel compiler jobs:

```bash
CARGO_BUILD_JOBS=2 cargo build --workspace --release --locked
```
