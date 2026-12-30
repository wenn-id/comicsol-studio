# Performance Report — Python vs Rust Backend

## Methodology & Hardware

All measurements were collected on the same host with identical isolated temporary data roots
and the same pinned native `comic-sol` binary (`407bf3ae`, `2.0.0rc6`):

- **Host**: Linux `aarch64` (Oracle ARM64 Ubuntu 24.04, 4x Neoverse-N1 cores, 23 GiB RAM)
- **Python baseline**: Python 3.11 + Uvicorn 0.35 + FastAPI 0.141.1 (`c9f98c3`)
- **Rust replacement**: `comicsol-studio` 0.3.0 (`rustc 1.101.0`, `--release`, thin LTO, stripped `10.4 MB` binary)
- **Samples**: 50 samples for `/healthz` and `/api/session`; 30 samples for `GET /api/projects/{id}` and `GET /api/projects`; 16-request concurrent burst for `/api/session`; single cold/warm startup transitions; `/proc/<pid>/status` (`VmRSS`) and `/proc/<pid>/fd` measurements.

## Backend Overhead Comparison (Python vs Rust)

| Metric | Python Baseline | Rust Release | Delta |
| --- | --- | --- | --- |
| Cold startup to `/healthz` 200 | `479.95 ms` | `73.85–102.89 ms` | **4.7–6.5x faster** |
| Warm startup to `/healthz` 200 | `486.70 ms` | `12.74 ms` | **38.2x faster** |
| Idle memory RSS | `48.89 MB` | `9.09 MB` | **5.4x lower (-81%)** |
| Peak memory RSS | `50.07 MB` | `14.06 MB` | **3.6x lower (-72%)** |
| Idle / Peak file descriptors | `7 / 9` | `11 / 30` | Bounded (Tokio + HTTP pool) |
| `/healthz` latency P50 | `1.41 ms` | `0.85–1.93 ms` | Parity / faster |
| `/api/session` latency P50 / P99 | `2.27 ms / 34.85 ms` | `1.22 ms / 18.90 ms` | **1.9x faster P50** |
| 16x concurrent `/api/session` burst | N/A | `29.68 ms` total | Non-blocking Tokio |
| `GET /api/projects/{id}` P50 / P95 | `5.61 ms / 7.11 ms` | `2.96 ms / 4.26 ms` | **1.9x faster** |
| `GET /api/projects` (2 projects) P50 | `17.13 ms` | `14.36 ms` | **1.2x faster** |
| `POST /api/projects` (4-page prompt) | `93.75 ms` | `115.72 ms` | Engine-bound (`comic-sol`) |
| `POST /api/projects` (1-page starter) | `797.10 ms` | `1238.93 ms` | Engine-bound (`comic-sol` init + identity) |
| Binary size (`comicsol-studio`) | Python venv + wheels | `10.4 MB` | Self-contained binary |
| Docker image size (compressed / unpacked) | Python 3.11 + wheels (~380 MB unpacked) | `62.1 MB` / `235 MB` | **Zero Python runtime** |

## Backend vs Engine Overhead Separation

- Pure Studio operations (startup, auth/CSRF, SQLite reads, cached project snapshots, static
  assets) saw **2x–38x latency improvements** and **72%–81% RSS reductions**.
- Operations dominated by the native `comic-sol` engine (`init`, `character-identity --derive`,
  `pages.prepare`, `project.finalize` PDF rendering, and lossless WebP conversion of full 1600x2400
  pages during `pages-record`) spend the vast majority of wall time inside the native binary or
  image codecs, as expected.
- Note on `create_1p_starter_ms`: the first starter call in a fresh Rust process also warms the
  in-memory `studio.meta` and `starter_cache` tables via one-shot `comic-sol init` probes;
  subsequent starter creations skip catalog probing.
- Note on `login_and_auth`: switching PBKDF2-HMAC-SHA256 (600,000 iterations) from pure-Rust
  generic `pbkdf2` to `ring::pbkdf2` (hardware SHA2 assembly) reduced the full 16+ iteration
  login test suite to **2.00 seconds** in `--release` while remaining 100% hash-compatible with
  Python's `hashlib.pbkdf2_hmac`.

## Workload Verification

- **1-page project (`minimal-one-page`)**: Verified full create -> render -> review -> compose -> finalize lifecycle (`tests/api_flow.rs`, `tests/native_engine_and_compat.rs`, Docker smoke test).
- **2-page project (`Rooftop Stories`, 4 panels)**: Verified full 18-step Playwright browser E2E (`3.34 MB` verified PDF) and `pages-record` + `pages-build`.
- **4-page project (Studio maximum `limits.pages = [1, 4]`)**: Verified creation and listing under benchmark. (Note: Comic Sol Studio enforces a maximum of 4 pages / 12 panels per comic in both the Python reference and Rust rewrite; 10-page projects are intentionally rejected by the engine's `1..=4` page limit.)
