# Comic Sol Studio

A full-stack creator application built directly on the
[Comic Sol engine](https://github.com/wenn-id/comicsol): write a story, shape the cast and
storyboard, render panels with the image model you choose (or upload your own art), review
every panel and page, and let the engine letter, compose, and bind a verified PDF.

Studio is a standalone **Rust** modular monolith (Axum + Tokio + bundled SQLite + Reqwest/rustls)
with zero Python runtime or build dependencies. It preserves the complete editorial landing page,
console UI, API contract, and SQLite database format.

## Status

Studio is in active development and is not yet a released Comic Sol surface. A live
preview runs at <https://wenn-id.github.io/comicsol-studio/> (see
[Pages preview](#pages-preview)).

## Requirements

- **Rust 1.101.0** (`rust-toolchain.toml` pins the toolchain)
- **Native `comic-sol` binary** built from `wenn-id/comicsol` at the commit pinned in
  `ENGINE_COMMIT` (`407bf3aef08b34c2cb6c2fc866b8982658558de1`, engine `2.0.0rc6`)
- **Node.js 22+** (optional, for frontend module unit tests and Playwright E2E verification)

No Python interpreter, virtualenv, pip, or Python package is required to build, test, or run Studio.

## Build and run

```bash
cargo build --workspace --release --locked
COMIC_SOL_BIN=/path/to/comic-sol ./target/release/comicsol-studio \
  --data-root /absolute/path/for/studio-data
```

Studio resolves the native `comic-sol` binary from `COMIC_SOL_BIN` or `PATH` and fails closed if
it is absent. For container deployment, see [docs/container-deployment.md](docs/container-deployment.md).

Open `http://127.0.0.1:8766/` for the landing page or `http://127.0.0.1:8766/studio/` for
the console. Studio binds loopback (`127.0.0.1`) only by default.

### Single-owner login (required for public hosting)

```bash
./target/release/comicsol-studio --data-root /absolute/path/for/studio-data --set-login
```

The command prompts for a username and hidden password (12–1024 characters) twice, stores a
salted PBKDF2-HMAC-SHA256 hash (600,000 iterations) in `<data_root>/login.sqlite3` (mode `0600`),
and immediately revokes all existing sessions. Setting `COMICSOL_STUDIO_PUBLIC_ORIGIN` fails closed
unless credentials are configured.

### Environment variables

| Variable | Default | Purpose |
| --- | --- | --- |
| `COMIC_SOL_BIN` | `PATH` lookup | Path to pinned native `comic-sol` binary |
| `COMICSOL_STUDIO_DATA_ROOT` | (required if `--data-root` omitted) | Absolute directory for SQLite DBs and project data |
| `COMICSOL_STUDIO_HOST` | `127.0.0.1` | Bind host (loopback enforced unless bridge opt-in set) |
| `COMICSOL_STUDIO_PORT` | `8766` | TCP listen port |
| `COMICSOL_STUDIO_PUBLIC_ORIGIN` | unset | Bare HTTPS origin (`https://studio.example.com`); requires `--set-login` |
| `COMICSOL_STUDIO_ALLOW_BRIDGE_BIND` | unset | Set `1` only inside a Docker bridge container with loopback host port publish |
| `COMICSOL_STUDIO_WEB_DIR` | auto-detected (`./web`) | Optional override for static frontend directory |
| `ANTHROPIC_API_KEY` | unset | Plan drafts & visual review with Claude (`claude-opus-5-5`, override `COMICSOL_STUDIO_ANTHROPIC_TEXT_MODEL`) |
| `OPENAI_API_KEY` | unset | Plan drafts & visual review (`gpt-5.4-mini`, `COMICSOL_STUDIO_OPENAI_TEXT_MODEL`) and image rendering (`gpt-image-2`, `COMICSOL_STUDIO_OPENAI_IMAGE_MODEL`) |

Without any provider keys every workflow step works locally by editing plans, uploading artwork,
and recording creator reviews.

## Test it

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
COMIC_SOL_BIN=/path/to/comic-sol cargo test --workspace --all-features --locked
COMIC_SOL_BIN=/path/to/comic-sol node tests/e2e/browser_e2e.mjs
```

- `tests/api_flow.rs`: full prompt-to-PDF production and portable archive round-trip against the
  real native engine, failed review regeneration, project CRUD, idempotency, outside edits, and
  path containment.
- `tests/app_and_security.rs`: `HostGuard`, CSRF, Origin, security headers, static assets & ETag
  revalidation, raster conforming limits, config/public-origin validation, static landing build,
  and SHA-256 preservation of all 46 frontend files.
- `tests/login_and_auth.rs`: owner authentication, secure cookies, logout revocation, session
  expiry, password reset, global rate limiting (`429` + `Retry-After: 300`), and live activation.
- `tests/providers_and_runs.rs`: strict planning schema, 2-round repair loop, OpenAI & Anthropic
  SSE clients against local mock HTTP servers, reference approval, batch render overlap guards,
  and AI auto-review.
- `tests/native_engine_and_compat.rs`: Docker bridge auth, concurrent read/write locking,
  post-commit SQLite recovery, ancillary PNG `tEXt` sanitization, oversized NDJSON frame discard,
  Python-created `studio.sqlite3` & `login.sqlite3` binary compatibility, golden API contract
  parity, and zero-Python repository enforcement.
- `tests/pages_and_web.rs`: WCAG AA contrast in both themes, frontend source rules, Node.js
  browser-module tests (including Verlet first-edition tear), Pages build rebasing, and full
  18-step Rooftop Stories recording + site build.
- `tests/e2e/browser_e2e.mjs`: headless Chromium Playwright E2E verifying landing, full Rooftop
  Stories workflow, PDF download, browser reload, server restart persistence, and zero console/5xx errors.

## Pages preview and public landing (zero Python)

Studio ships built-in subcommands replacing all legacy Python tooling:

```bash
# Record a real Rooftop Stories session and build the GitHub Pages preview:
COMIC_SOL_BIN=/path/to/comic-sol ./target/release/comicsol-studio pages-record --sample pages/sample --out recording
./target/release/comicsol-studio pages-build --recording recording --out _site --base /comicsol-studio/

# Build the static public Cloudflare Pages landing surface (excludes /studio/ and /demo/):
./target/release/comicsol-studio build-landing --out public_site --studio-origin https://studio.comicsol.com
```

## Architecture

```
browser                         comicsol-studio (Rust / Axum)             Comic Sol engine
--------------------------      ------------------------------------      ----------------
/            landing page       middleware/  HostGuard, LoginGuard, CSP
/studio/...  console     --->   api/         Axum routes & multipart
                                services/    Studio, rasters, WebP cache
                                database/    SQLite WAL (studio + login)
                                providers/   OpenAI, Anthropic (reqwest)
                                engine/      NDJSON gateway + CLI   --->  comic-sol (native Rust+Blood)
```

For full documentation, see:
- [docs/architecture.md](docs/architecture.md)
- [docs/development.md](docs/development.md)
- [docs/api-reference.md](docs/api-reference.md)
- [docs/database-migration.md](docs/database-migration.md)
- [docs/container-deployment.md](docs/container-deployment.md)
- [docs/backup-restore.md](docs/backup-restore.md)
- [docs/rollback.md](docs/rollback.md)
- [docs/performance-report.md](docs/performance-report.md)
- [docs/production-readiness.md](docs/production-readiness.md)
- [SECURITY.md](SECURITY.md)

## Bundled third-party files

| File | Source | License |
| --- | --- | --- |
| `web/assets/vendor/three.module.min.js`, `three.core.min.js` | `three@0.185.1` from npm (`build/`) | MIT (`three-LICENSE.txt`) |
| `web/assets/fonts/Manrope-Variable.woff2` | `google/fonts` `Manrope[wght].ttf`, Latin subset | SIL OFL 1.1 |
| `web/assets/fonts/ComicNeue-Bold.ttf` | `wenn-id/comicsol` `assets/fonts` | SIL OFL 1.1 |
