# Architecture — Comic Sol Studio (Rust Backend)

## Overview

Comic Sol Studio is a single-binary **Rust modular monolith** that serves the existing static
frontend (`web/`) and HTTP API (`/api/*`), persists workspace metadata in SQLite, optionally
integrates with OpenAI and Anthropic over `reqwest` (`rustls`), and delegates all comic engine
operations to the pinned native Rust+Blood `comic-sol` binary (`ENGINE_COMMIT`).

```
+-------------------+        HTTP/1.1        +------------------------------------------+
| Browser           | <--------------------> | comicsol-studio (Rust / Axum / Tokio)    |
|  /       landing  |   HostGuard (outer)    |  src/middleware/security.rs              |
|  /login  auth     |   LoginGuard (inner)   |  src/auth/ (PBKDF2 + HMAC-SHA256 CSRF)   |
|  /studio console  |   require_writer       |  src/api/ (41 routes, multipart, ETag)   |
+-------------------+                        |  src/services/studio.rs (locks, runs)    |
                                             |  src/services/rasters.rs (conform, WebP) |
                                             |  src/database/store.rs (SQLite WAL)      |
                                             |  src/providers/ (OpenAI, Anthropic SSE)  |
                                             |  src/engine/client.rs + gateway.rs       |
                                             +---------------------+--------------------+
                                                                   | NDJSON stdin/stdout
                                                                   | + one-shot --json CLI
                                                                   v
                                             +------------------------------------------+
                                             | comic-sol (pinned Rust+Blood binary)     |
                                             | ENGINE_COMMIT: 407bf3ae (v2.0.0rc6)      |
                                             +------------------------------------------+
```

## Module Structure

- `src/main.rs`: CLI (`clap`) supporting server mode (`--data-root`, `--port`, `--set-login`) and
  zero-Python subcommands (`pages-record`, `pages-build`, `build-landing`, `healthcheck`).
- `src/config.rs`: Typed configuration, environment variable parsing, loopback enforcement,
  `COMICSOL_STUDIO_ALLOW_BRIDGE_BIND`, strict HTTPS DNS validation for `public_origin`, redacted
  `ProviderKeys`.
- `src/error.rs`: Unified `StudioError` serialized as `{"error":{"code","message","hint","details"}}`
  with `Cache-Control: no-store`.
- `src/database/store.rs`: Bundled SQLite (`rusqlite`) with WAL mode, `PRAGMA foreign_keys=ON`,
  30s `busy_timeout`, `BEGIN IMMEDIATE` write transactions, schema version `1` compatibility, and
  startup recovery of interrupted runs.
- `src/auth/`: `Login` (`login.sqlite3`, `ring::pbkdf2` 600k iterations, 7-day sessions, global
  10/5m rate limiter) and `CsrfTokens` (HMAC-SHA256 persisted in `studio.sqlite3`).
- `src/middleware/security.rs`: `HostGuard` + 7 security headers, `LoginGuard`, `same_origin`,
  `require_writer`, cookie builders.
- `src/engine/`:
  - `client.rs`: Per-`data_root` lazy pool of persistent `comic-sol studio --root` NDJSON children
    with bounded 2 MiB line reads, dedicated stderr draining, response-ID checking, timeout killing,
    and immediate transport discard on framing errors; plus bounded `run_cli` for one-shot
    `comic-sol --json` commands.
  - `gateway.rs`: Single integration boundary for all engine operations (starters, layouts,
    validation, plan publishing, identity-lock prompt authoring, handoff prepare/inspect/accept with
    mandatory panel promotion verification, panel/page review, lettering/composition, finalization,
    archive import/export, project fingerprinting, and symlink/reparse-safe containment).
- `src/providers/`: Provider-neutral planning schemas and 2-round repair loop (`planning.rs`),
  OpenAI Responses + Images client (`openai.rs`), and Anthropic SSE Messages client (`anthropic.rs`).
- `src/services/`: `Studio` service orchestrating per-project `parking_lot::ReentrantMutex`
  serialization, snapshot caching, revision sync, WebP thumbnail caching, candidate staging, and
  bounded background worker execution; `rasters.rs` image format validation, EXIF orientation,
  alpha flattening, and Lanczos3 conforming.
- `src/api/`: Axum router (`routes.rs`) and thin handlers (`handlers.rs`) dispatching blocking I/O
  onto Tokio's blocking pool.
- `src/tooling/`: Zero-Python replacements for Pages recording, Pages preview assembly, and
  Cloudflare public landing builds.

## Engine Integration Decision (NDJSON Gateway vs Direct Crate Linking)

We evaluated direct Rust library linking against the pinned `wenn-id/comicsol` repository versus
driving the compiled `comic-sol` binary over its NDJSON `studio` gateway and `--json` CLI.

**Chosen approach: Native NDJSON subprocess gateway + bounded CLI.**

Rationale:
1. `wenn-id/comicsol` compiles and links Blood workflow modules via `build.rs` using the Blood
   compiler. Keeping the process boundary lets `comicsol-studio` compile with pure `cargo` (no Blood
   toolchain required when developing or container-building Studio).
2. Crash containment: an engine OOM or panic in raster/PDF processing cannot crash the HTTP server
   or drop other requests.
3. Contract fidelity: preserves all 26 `StudioGateway` operations, data-root pinning, and exact
   `ENGINE_COMMIT` reproducibility without modifying the engine repository.
