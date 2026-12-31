# Backend Inventory — Python to Rust Migration

**Repository:** `https://github.com/wenn-id/comicsol-studio`  
**Base commit:** `c9f98c315d29a44a740672799129c0f04e8234e3`  
**Working branch:** `native/full-rust-backend`  
**Pinned native engine:** `wenn-id/comicsol` @ `407bf3aef08b34c2cb6c2fc866b8982658558de1` (`comic-sol 2.0.0rc6`)

## 1. Python Source Modules

| Original Module | Responsibility | Rust Replacement | Compatibility Requirements | Verification Method | Status |
| --- | --- | --- | --- | --- | --- |
| `comicsol_studio/__init__.py` | Package version (`0.3.0`) | `Cargo.toml` + `src/lib.rs` (`VERSION`) | Same Studio version metadata | Unit & `/api/session` contract test | VERIFIED |
| `comicsol_studio/__main__.py` | CLI launcher (`--data-root`, `--port`, `--set-login`), interactive hidden password prompt | `src/main.rs` (`clap` + `rpassword`) | Same flags, exit codes, stderr startup banner, loopback default, `--set-login` exits without starting server | CLI integration tests | VERIFIED |
| `comicsol_studio/config.py` | Typed config, env vars, loopback check, `public_origin` DNS validation, `allowed_hosts()`, redacted `ProviderKeys` | `src/config.rs` | Exact env var names, defaults (`127.0.0.1`, `8766`, model IDs), validation rules, key redaction in `Debug` | Unit tests + Docker bridge tests | VERIFIED |
| `comicsol_studio/errors.py` | Unified error envelope `{"error":{"code","message","hint","details"}}` with `Cache-Control: no-store` | `src/error.rs` (`thiserror` + Axum `IntoResponse`) | Byte-compatible JSON envelope & HTTP statuses (400, 401, 403, 404, 409, 410, 413, 422, 429, 500) | Differential contract tests | VERIFIED |
| `comicsol_studio/security.py` | `CsrfTokens` (HMAC-SHA256 backed by `meta.csrf_secret`), `HostGuard` middleware + 7 security headers, `same_origin`, `require_writer` | `src/middleware/security.rs` + `src/auth/csrf.rs` | Exact header names/values, CSP string, cookie names, double-submit CSRF validation, survival across restarts | Security & header tests | VERIFIED |
| `comicsol_studio/auth.py` | `Login` (`login.sqlite3`, PBKDF2-HMAC-SHA256 600k iterations, 7-day sessions, 32-session cap, 10/5min global throttle) + `LoginGuard` middleware | `src/auth/login.rs` + `src/auth/middleware.rs` | Binary-compatible with Python-created `login.sqlite3` (exact PBKDF2 parameters, SHA-256 hex token hash, Unix float seconds, `0600` file perms) | Cross-backend DB compatibility + login tests | VERIFIED |
| `comicsol_studio/store.py` | `Store` (`studio.sqlite3` WAL, `meta`, `projects`, `creations`, `runs`, `events`, startup stale-run recovery, overlap guard) | `src/database/store.rs` (`rusqlite` bundled SQLite) | Binary-compatible with Python-created `studio.sqlite3`, same schema version (`1`), WAL, `PRAGMA foreign_keys=ON`, `BEGIN IMMEDIATE`, `busy_timeout=30000` | Cross-backend DB compatibility + concurrency tests | VERIFIED |
| `comicsol_studio/rasters.py` | Image validation (PNG/JPEG/WEBP, <=40 MB, <=64M pixels), EXIF orientation, alpha flattening on white, exact center-crop + Lanczos resize or `>=512` reference upscale, RGB PNG output | `src/services/rasters.rs` (`image` + EXIF orientation + `fast_image_resize` / Lanczos3) | Reject unsupported formats (GIF/XBM) and oversized output before allocation; output opaque RGB PNG at exact target dimensions | Unit & raster contract tests | VERIFIED |
| `comicsol_studio/native_client.py` | Persistent `comic-sol studio --root` NDJSON subprocess pool per data root (lazy spawn, 2 MiB frame bound, response-ID verification, discard-on-framing-error, clean shutdown) + one-shot `comic-sol --json` CLI runner | `src/engine/client.rs` + `src/engine/protocol.rs` | Same binary resolution (`COMIC_SOL_BIN` then `PATH`), `--version` probe, never invokes shell, bounded frames, stderr draining, no silent replay of mutations | Engine lifecycle & framing fault-injection tests | VERIFIED |
| `comicsol_studio/engine.py` | Single engine integration boundary: catalogs, layouts, starters, symlink/reparse-safe contained reads, SHA-256 project fingerprint, plan validation/publishing, prompt/identity generation, handoff prepare/inspect/accept (mandatory `promoted_path` for panels), panel/page review, compose, finalize, archive export/import, engine events | `src/engine/gateway.rs` | Exact canonical LF-only sorted JSON, exact prompt format & identity block, all native gateway ops & CLI fallbacks | Integration tests against real `comic-sol` binary | VERIFIED |
| `comicsol_studio/service.py` | `Studio` service layer: per-project `ReentrantMutex`/`Mutex` locking, revision sync, snapshot caching, thumbnails (WebP 240/480/960 cached), candidate staging, async background runs (`tokio::spawn_blocking` / worker pool), trash deletion | `src/services/studio.rs` | Identical JSON snapshot schema, revision semantics, concurrent lock serialization, post-commit SQLite recovery, candidate preservation | API flow, concurrency, and recovery tests | VERIFIED |
| `comicsol_studio/api.py` | FastAPI `/api/*` router (33 endpoints), header extraction (`X-Revision`, `Idempotency-Key`), bounded multipart uploads (40 MB image / 512 MB archive), `FileResponse` cache headers | `src/api/*.rs` (Axum router) | 100% route, method, status, header, and JSON parity | Differential + integration tests | VERIFIED |
| `comicsol_studio/app.py` | FastAPI app factory, lifespan shutdown, `/healthz`, `/`, `/studio`, `/studio/{*path}`, `/login`, `/logout`, `/assets` static files with `Cache-Control: no-cache` + ETag, middleware ordering (`HostGuard` outer -> `LoginGuard` -> router) | `src/api/routes.rs` + `src/shutdown.rs` | Identical route & middleware precedence, HTML template escaping on `/login`, graceful shutdown | Full HTTP & browser E2E tests | VERIFIED |
| `comicsol_studio/providers/__init__.py` | Provider registry (`Providers`), `describe()`, `review_panel()`, `review_page()` | `src/providers/mod.rs` | Same provider capability shape, never exposes keys, ordered check verification | Provider contract tests | VERIFIED |
| `comicsol_studio/providers/planning.py` | `PlanRequest`, strict `draft_schema()`, `SYSTEM_PROMPT`, `REVIEW_SYSTEM_PROMPT`, `assemble()`, `draft_plan()` 2-round repair loop, review prompts/schemas | `src/providers/planning.rs` | Identical strict JSON schemas, deterministic assembly, 2-round repair loop, review prompt formatting | Unit + differential tests | VERIFIED |
| `comicsol_studio/providers/openai_api.py` | OpenAI `/v1/responses` structured JSON + `/v1/images/generations` & `/v1/images/edits` multipart via HTTP | `src/providers/openai.rs` (`reqwest` + `rustls`) | Identical request payloads, orientation snapping (`1024x1024`, `1024x1536`, `1536x1024`), error mapping (401, 429 quota/rate, safety/moderation, refusal) | Local mock HTTP server tests | VERIFIED |
| `comicsol_studio/providers/anthropic_text.py` | Anthropic `/v1/messages` streaming SSE with `anthropic-beta: server-side-fallback-2026-07-01`, `fallbacks: "default"`, adaptive thinking, structured JSON output | `src/providers/anthropic.rs` (`reqwest` + `rustls`) | Identical request body/headers, SSE stream parsing, error status & `stop_reason` (`refusal`, `max_tokens`) mapping | Local mock HTTP server tests | VERIFIED |

## 2. Tooling, Scripts, and Deployment Assets

| Original Asset | Responsibility | Replacement | Status |
| --- | --- | --- | --- |
| `pages/record.py` | Drives real Studio + engine through Rooftop Stories sample to emit `recording.json` + WebP/PDF/MD files | Rust binary subcommand `comicsol-studio pages-record` (or `src/bin/comicsol_pages.rs`) | VERIFIED |
| `pages/build.py` | Copies `web/` + `pages/demo/` + recording, rebases root-absolute paths onto `--base`, injects demo layer, verifies no leaked root paths | Rust subcommand `comicsol-studio pages-build` | VERIFIED |
| `deploy/build_landing.py` | Copies `web/index.html` + `web/assets/`, rewrites `/studio/` CTA to `--studio-origin`, emits Cloudflare `_headers` | Rust subcommand `comicsol-studio build-landing` | VERIFIED |
| `Dockerfile` / `docker-compose.yml` | Python 3.11 slim runtime + wheel build | Multi-stage Rust builder -> minimal Debian/distroless runtime (zero Python), `compose.yaml` + `.env.example` | VERIFIED |
| `deploy/comicsol-studio.service` | systemd unit running `.venv/bin/python -m comicsol_studio` | systemd unit running `/usr/local/bin/comicsol-studio` | VERIFIED |
| `.github/workflows/ci.yml` | Python + Node matrix on Ubuntu/macOS/Windows | Rust (`fmt`, `clippy`, `test`, `audit`) + Node/Playwright + Docker + zero-Python check across Ubuntu/macOS/Windows | VERIFIED |
| `.github/workflows/pages.yml` | Python `pages/record.py` + `pages/build.py` | Rust `comicsol-studio pages-record` + `pages-build` (zero Python) | VERIFIED |
| `comicsol_studio/web/` (46 files) | Static landing, console, login HTML/CSS/JS/fonts/images/vendor | Moved verbatim to `web/` (0 byte changes; verified via SHA-256 manifest) | VERIFIED |

## 3. Environment Variables Inventory

| Variable | Default | Purpose |
| --- | --- | --- |
| `COMIC_SOL_BIN` | `PATH` lookup for `comic-sol` | Path to pinned native Rust+Blood engine binary |
| `COMICSOL_STUDIO_DATA_ROOT` | (required if `--data-root` omitted) | Absolute directory for SQLite DBs, projects, staging, exports, trash, cache |
| `COMICSOL_STUDIO_HOST` | `127.0.0.1` | Bind host (loopback required unless bridge bind opted in) |
| `COMICSOL_STUDIO_PORT` | `8766` | TCP listen port (`1..=65535`) |
| `COMICSOL_STUDIO_PUBLIC_ORIGIN` | unset | Optional bare HTTPS origin (`https://host.tld`); requires owner login enabled |
| `COMICSOL_STUDIO_ALLOW_BRIDGE_BIND` | unset (`false`) | Opt-in (`1`/`true`/`yes`) to bind non-loopback (e.g. `0.0.0.0` in Docker bridge) |
| `COMICSOL_STUDIO_WEB_DIR` | auto-resolved (`./web` or adjacent to binary) | Optional override for static web asset root (new operational convenience; defaults automatically) |
| `OPENAI_API_KEY` | unset | Optional OpenAI API key for planning, visual review, and image rendering |
| `ANTHROPIC_API_KEY` | unset | Optional Anthropic API key for planning and visual review |
| `COMICSOL_STUDIO_OPENAI_IMAGE_MODEL` | `gpt-image-2` | OpenAI image model ID |
| `COMICSOL_STUDIO_OPENAI_TEXT_MODEL` | `gpt-5.4-mini` | OpenAI text/vision model ID |
| `COMICSOL_STUDIO_ANTHROPIC_TEXT_MODEL` | `claude-opus-5-5` | Anthropic text/vision model ID |

## 4. Background Tasks & Concurrency Model

- **Async background runs** (`plan-draft`, `render`, `render-batch`, `panel-review`, `page-review`): persisted in SQLite `runs` table with states `queued` -> `running` -> `succeeded` | `failed`. Duplicate active `(project_id, kind, subject)` returns existing active run; overlapping `render` and `render-batch` on the same project returns `409 render_busy`.
- **No WebSocket / SSE endpoints** in Studio's own HTTP API (console polls `GET /api/projects/{id}/runs/{run_id}`). Anthropic upstream provider uses SSE streaming internally to receive the complete message.
- **Per-project synchronization**: reentrant/per-project lock serializes reads (`project`, `list_projects`) and mutations (`_project`) around filesystem fingerprinting and SQLite revision sync.
