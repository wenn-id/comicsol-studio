# Comic Sol Studio — Full Rust Backend Rewrite Handoff

- **Repository:** `https://github.com/wenn-id/comicsol-studio`
- **Branch:** `native/full-rust-backend` (branched from `origin/main` @ `c9f98c315d29a44a740672799129c0f04e8234e3`)
- **Worktree:** `/home/ubuntu/comicsol-studio-rust`
- **Pinned Engine:** `wenn-id/comicsol` @ `407bf3aef08b34c2cb6c2fc866b8982658558de1` (`comic-sol 2.0.0rc6`)
- **Latest Commit SHA:** `c9f98c315d29a44a740672799129c0f04e8234e3` (base; initial commits pending)

## Phase Status

- **Phase 0 (VPS Environment & Safety):** DONE
  - Ubuntu 24.04 ARM64 (`aarch64`), 4 CPU cores, 23 GiB RAM (15 GiB available), 43 GiB disk free.
  - Toolchains verified: `rustc 1.101.0`, `cargo 1.101.0`, `clang`, `cmake`, `docker`, `node v22.23.5`, `google-chrome 156.0.8078.47`, `playwright` available locally, `comic-sol 2.0.0rc6` prebuilt at `/home/ubuntu/comicsol-native/rust/status/target/release/comic-sol`.
  - Existing services untouched (port 8766 already occupied on host; dev/test servers bind ephemeral `127.0.0.1:0` or unused high ports).
- **Phase 1 (Complete Backend Inventory):** IN PROGRESS (4 migration docs written under `docs/migration/`)
- **Phase 2 (Baseline & Contract Capture):** IN PROGRESS (running Python baseline suite, capturing golden SQLite/HTTP fixtures, frontend hashes, baseline benchmarks & screenshots)
- **Phases 3–17:** PENDING

## Key Architecture Decisions

1. **Native Engine Integration (Phase 6):** Use the pinned native `comic-sol` binary via persistent NDJSON `comic-sol studio --root` gateway (lazy per-`data_root` pool) + bounded `comic-sol --json` CLI commands. Rationale: preserves Blood build isolation (Studio compiles with pure `cargo`), crash containment, exact `ENGINE_COMMIT` contract, and all 26 StudioGateway operations without modifying `wenn-id/comicsol`.
2. **SQLite Driver (Phase 7):** `rusqlite` with `bundled` feature — zero system `libsqlite3` dependency, deterministic SQLite version, exact `BEGIN IMMEDIATE` / `busy_timeout` / `PRAGMA foreign_keys=ON` / `WAL` control, 100% compatible with existing Python `studio.sqlite3` and `login.sqlite3`.
3. **Frontend Assets (Phase 5):** Relocate `comicsol_studio/web/` to `web/` with zero modifications (46 files SHA-256 verified before and after).
4. **Pages & Landing Tooling (Phase 10):** Replace `pages/record.py`, `pages/build.py`, and `deploy/build_landing.py` with built-in Rust subcommands on `comicsol-studio` (`pages-record`, `pages-build`, `build-landing`) so zero Python is needed for Pages preview or Cloudflare landing builds.

## Next Exact Step

Finish Phase 2 baseline capture (golden SQLite DBs, HTTP contract fixtures, Python performance numbers, baseline Playwright screenshots), commit checkpoint 1, then begin Phase 3 Rust workspace implementation.
