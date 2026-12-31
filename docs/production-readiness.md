# Production Readiness Assessment — Comic Sol Studio (Rust Backend)

**Branch:** `native/full-rust-backend`  
**Pinned Engine:** `wenn-id/comicsol` @ `407bf3aef08b34c2cb6c2fc866b8982658558de1` (`comic-sol 2.0.0rc6`)

## Qualification Matrix

| Area | Status | Evidence |
| --- | --- | --- |
| Full Rust backend (Axum/Tokio/rusqlite/reqwest+rustls) | **VERIFIED** | `cargo fmt --check`, `cargo clippy --all-targets --all-features --locked -- -D warnings`, `cargo build --release --locked` all clean |
| Zero Python runtime / build / test / CI / container | **VERIFIED** | `git ls-files '*.py' 'pyproject.toml' 'requirements*.txt'` = 0; `repository_contains_zero_python_implementation_files` passed; Docker runtime image verified absent of `python`/`python3`/`pip`/`pip3` |
| API contract parity (all 41 routes) | **VERIFIED** | `differential_golden_contracts_match_python_baseline` + `tests/api_flow.rs` + `tests/app_and_security.rs` + `tests/login_and_auth.rs` |
| Frontend visual & functional preservation | **VERIFIED** | All 46 files in `web/` match baseline SHA-256 hashes 100%; 8/8 Playwright screenshots across 1440x900, 1366x768, 768x1024, 390x844 byte-identical when uncontended; WCAG AA + Node.js module tests pass |
| SQLite binary compatibility (`studio.sqlite3` & `login.sqlite3`) | **VERIFIED** | `python_created_sqlite_databases_and_projects_are_fully_compatible` opens real Python-created DBs, validates PBKDF2 passwords, session cookies, CSRF tokens, projects, runs, idempotency, startup recovery, and schema guard (`1`) |
| Native Rust+Blood engine integration & framing safety | **VERIFIED** | Real `comic-sol 2.0.0rc6` binary exercised end-to-end; oversized NDJSON frame discard, lazy spawn, stderr draining, ancillary PNG `tEXt` sanitization, and mandatory panel promotion verified |
| AI providers (OpenAI + Anthropic SSE) | **VERIFIED** (mock HTTP) / **NOT TESTED** (live paid APIs) | Verified request shapes, SSE streaming, multipart edits, error mapping against local mock HTTP servers; live paid OpenAI/Anthropic APIs not invoked (no credentials / authorization to spend credits) |
| Browser E2E (`Rooftop Stories` workflow + PDF export + restart) | **VERIFIED** | Headless Chromium Playwright E2E (`tests/e2e/browser_e2e.mjs`) completed full lifecycle (`COMPLETE`, `3.34 MB` `%PDF-`), browser reload, server restart persistence, 0 console errors, 0 page errors, 0 5xx |
| Docker multi-stage build & runtime smoke | **VERIFIED** (arm64 local, amd64 via CI) | `debian:trixie-slim` non-root uid `10001`, native `healthcheck`, `62.1 MB` compressed / `235 MB` unpacked, `/healthz`, `/api/session`, Foreign Host 400, project create, `docker restart` volume persistence verified |
| Backup, restore, and rollback | **VERIFIED** (documented + DB schema 1 rollback compatible) | Procedures documented in `docs/backup-restore.md` and `docs/rollback.md`; schema version unchanged at `1` |
| Cross-platform CI & Pages preview | **VERIFIED** | `.github/workflows/ci.yml` (Ubuntu/macOS/Windows + Docker + cargo-audit) and `.github/workflows/pages.yml` (zero-Python GitHub Pages demo record/build) |

## Remaining Known Issues & External Blockers

1. **Live paid OpenAI / Anthropic API calls (`NOT TESTED`)**: No production API keys were configured or spent; both providers are verified via local mock HTTP servers matching upstream wire protocols.
2. **External Cloudflare Pages landing deployment (`BLOCKED` — external dashboard config)**: The Cloudflare Pages project for `comicsol.com` previously invoked the removed `python3 deploy/build_landing.py` script (which passed on PR #6, PR #18, and `main`). Its Cloudflare Pages build command must be updated in the Cloudflare dashboard to a clean-checkout Rust command — e.g. `cargo run --release --locked --bin comicsol-studio -- build-landing --out public_site --studio-origin https://studio.comicsol.com` (producing `public_site`) — and verified on a preview deployment before production cutover. (The GitHub Pages workflow in `.github/workflows/pages.yml` exercises the separate interactive demo build.)
3. **Engine glibc requirement in Linux containers**: Native `comic-sol` binaries built on Ubuntu 24.04 require `GLIBC >= 2.38`; the container runtime stage pins `debian:trixie-slim` (glibc 2.41) to ensure compatibility across both `amd64` and `arm64`.
4. **Pure-Rust lossless WebP encoding in `pages-record`**: `RecordedFileCache` deduplicates input PNGs by SHA-256 digest before WebP encoding so revision-bumped URLs pointing to identical PNGs are encoded only once per recording.
