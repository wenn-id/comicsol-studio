# AGENTS.md — Comic Sol Studio

Repository guidance for coding agents working on `wenn-id/comicsol-studio`.

## Architecture & Boundaries

- **Backend**: Rust 2024 edition (`Cargo.toml`, `rust-toolchain.toml` pinned to `1.101.0`), Axum 0.8 + Tokio + bundled SQLite (`rusqlite`) + `reqwest` (`rustls-tls`).
- **Engine boundary**: `src/engine/` is the ONLY boundary communicating with the pinned native Rust+Blood `comic-sol` binary (`ENGINE_COMMIT`). Never import or depend on Python or modify `wenn-id/comicsol` from this repository.
- **Frontend**: `web/` is served directly by Rust with zero build step. Keep `web/` free of em dashes (`—`), inline `<script>` tags, `innerHTML`, and remote third-party origins (`tests/pages_and_web.rs` enforces WCAG AA contrast and source rules).
- **Zero Python invariant**: Do not add `.py` files, `pyproject.toml`, `requirements*.txt`, PyO3, or Python CI steps. `tests/native_engine_and_compat.rs` and `.github/workflows/ci.yml` enforce zero tracked Python files.

## Verification Commands

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
COMIC_SOL_BIN=/path/to/comic-sol cargo test --workspace --all-features --locked
cargo build --workspace --release --locked
```

## Security & Data Preservation Rules

- Never weaken `HostGuard`, `LoginGuard`, CSRF double-submit verification, `same_origin`, or path containment (`engine::contained`).
- Preserve binary compatibility with SQLite schema version `1` in `studio.sqlite3` and `login.sqlite3`.
- Never log secrets, API keys, passwords, cookies, or session tokens.
- Never bind non-loopback addresses without explicit `COMICSOL_STUDIO_ALLOW_BRIDGE_BIND=1`.
