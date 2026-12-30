# Python Removal Checklist

Every Python file, dependency, build step, and runtime reference must be replaced and verified removed before finalizing the PR.

## Files to Remove (after Rust parity & tests pass)

- [ ] `comicsol_studio/__init__.py`
- [ ] `comicsol_studio/__main__.py`
- [ ] `comicsol_studio/api.py`
- [ ] `comicsol_studio/app.py`
- [ ] `comicsol_studio/auth.py`
- [ ] `comicsol_studio/config.py`
- [ ] `comicsol_studio/engine.py`
- [ ] `comicsol_studio/errors.py`
- [ ] `comicsol_studio/native_client.py`
- [ ] `comicsol_studio/rasters.py`
- [ ] `comicsol_studio/security.py`
- [ ] `comicsol_studio/service.py`
- [ ] `comicsol_studio/store.py`
- [ ] `comicsol_studio/providers/__init__.py`
- [ ] `comicsol_studio/providers/anthropic_text.py`
- [ ] `comicsol_studio/providers/openai_api.py`
- [ ] `comicsol_studio/providers/planning.py`
- [ ] `pyproject.toml`
- [ ] `deploy/__init__.py`
- [ ] `deploy/build_landing.py`
- [ ] `pages/record.py`
- [ ] `pages/build.py`
- [ ] `tests/__init__.py`
- [ ] `tests/support.py`
- [ ] `tests/test_api_flow.py`
- [ ] `tests/test_app.py`
- [ ] `tests/test_deployment.py`
- [ ] `tests/test_login.py`
- [ ] `tests/test_native_engine.py`
- [ ] `tests/test_pages.py`
- [ ] `tests/test_providers.py`
- [ ] `tests/test_web.py`

## Assets Relocated (Byte-Identical)

- [ ] `comicsol_studio/web/` -> `web/` (46 files, SHA-256 verified identical)
- [ ] `pages/sample/source/request.json` relative art paths updated from `../../../comicsol_studio/web/...` to `../../../web/...`

## Infrastructure & Verification Gates

- [ ] `Dockerfile`: multi-stage Rust builder -> minimal runtime image with zero Python, zero `pip`, zero build toolchain, non-root `comicsol` user, native healthcheck without Python
- [ ] `compose.yaml` (and remove/update `docker-compose.yml`): zero Python healthcheck or commands
- [ ] `deploy/comicsol-studio.service`: invokes `/usr/local/bin/comicsol-studio` directly
- [ ] `.github/workflows/ci.yml`: zero `setup-python`, zero `pip`, zero `ruff`, adds explicit zero-Python verification step
- [ ] `.github/workflows/pages.yml`: zero `setup-python`, uses Rust `comicsol-studio pages-record` and `pages-build`
- [ ] `git ls-files '*.py' 'pyproject.toml' 'requirements*.txt'` returns empty
- [ ] `docker run --rm --entrypoint sh comicsol-studio:local -c 'command -v python python3 pip pip3'` fails (no Python in image)
