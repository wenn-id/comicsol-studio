# Python Removal Checklist — Verified Complete

Every legacy Python module, dependency, script, test suite, Docker stage, and CI step has been
replaced with Rust and verified removed from the working branch `native/full-rust-backend`.

## Removed Python Files (All Completed)

- [x] `comicsol_studio/__init__.py`
- [x] `comicsol_studio/__main__.py`
- [x] `comicsol_studio/api.py`
- [x] `comicsol_studio/app.py`
- [x] `comicsol_studio/auth.py`
- [x] `comicsol_studio/config.py`
- [x] `comicsol_studio/engine.py`
- [x] `comicsol_studio/errors.py`
- [x] `comicsol_studio/native_client.py`
- [x] `comicsol_studio/rasters.py`
- [x] `comicsol_studio/security.py`
- [x] `comicsol_studio/service.py`
- [x] `comicsol_studio/store.py`
- [x] `comicsol_studio/providers/__init__.py`
- [x] `comicsol_studio/providers/anthropic_text.py`
- [x] `comicsol_studio/providers/openai_api.py`
- [x] `comicsol_studio/providers/planning.py`
- [x] `pyproject.toml`
- [x] `deploy/__init__.py`
- [x] `deploy/build_landing.py` (replaced by `comicsol-studio build-landing`)
- [x] `pages/record.py` (replaced by `comicsol-studio pages-record`)
- [x] `pages/build.py` (replaced by `comicsol-studio pages-build`)
- [x] `tests/__init__.py`, `tests/support.py`, `tests/test_*.py` (replaced by Rust integration suites + Playwright E2E)
- [x] `docker-compose.yml` (replaced by zero-Python `compose.yaml`)

## Relocated Frontend Assets (Byte-Identical)

- [x] `comicsol_studio/web/` -> `web/` (46 files; SHA-256 verified identical to `tests/fixtures/frontend_sha256.txt`)
- [x] `pages/sample/source/request.json` relative art paths updated to `../../../web/assets/img/...`

## Verified Zero-Python Gates

- [x] `Dockerfile`: multi-stage `rust:1.101-slim-bookworm` -> `debian:trixie-slim`, zero Python/pip/toolchain, non-root `comicsol` uid 10001, native `comicsol-studio healthcheck`
- [x] `compose.yaml` + `.env.example`: loopback-only port publish, resource limits, native healthcheck
- [x] `deploy/comicsol-studio.service`: invokes `/usr/local/bin/comicsol-studio` directly
- [x] `.github/workflows/ci.yml`: zero `setup-python`, zero `pip`, explicit zero-Python gate, Docker smoke test, `cargo-audit`
- [x] `.github/workflows/pages.yml`: zero `setup-python`, uses `comicsol-studio pages-record` + `pages-build`
- [x] `git ls-files '*.py' 'pyproject.toml' 'requirements*.txt'` returns empty (verified by `repository_contains_zero_python_implementation_files` test & CI)
- [x] `docker run --rm --entrypoint sh comicsol-studio:rust-test -c 'command -v python || command -v python3 || command -v pip || command -v pip3'` returns non-zero (confirmed zero Python in container)
