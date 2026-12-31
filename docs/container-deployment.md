# Container Deployment — Comic Sol Studio (Zero-Python Rust Image)

Comic Sol Studio runs as a single-creator **Rust** binary backed by the pinned native
Rust+Blood `comic-sol` binary (`ENGINE_COMMIT`). The runtime container is based on
`debian:trixie-slim` and contains **zero Python interpreter, zero pip, and zero build toolchain**.

## Build the image

Place the compiled native `comic-sol` binary (built from `wenn-id/comicsol` at
`ENGINE_COMMIT` for your target Linux architecture) at `engine/comic-sol`, then build:

```bash
mkdir -p engine
cp /path/to/comic-sol engine/comic-sol
chmod 0755 engine/comic-sol
docker build -t comicsol-studio:local .
```

During build, the image:
1. Compiles `comicsol-studio` in `rust:1.101-slim-bookworm` with `--release --locked`.
2. Copies only `/usr/local/bin/comicsol-studio`, `/usr/local/bin/comic-sol`, and
   `/usr/local/share/comicsol-studio/web` into `debian:trixie-slim`.
3. Verifies both `--version` probes and asserts that `python`, `python3`, `pip`, and `pip3`
   are absent.
4. Drops privileges to non-root user `comicsol` (uid `10001`).

## Run with Docker Compose (host loopback)

```bash
cp .env.example .env
# Edit .env if adding optional OPENAI_API_KEY / ANTHROPIC_API_KEY or custom port
docker compose -f compose.yaml up -d
curl -fsS http://127.0.0.1:8766/healthz
```

`compose.yaml`:
- Publishes `127.0.0.1:${COMICSOL_STUDIO_PORT:-8766}:${COMICSOL_STUDIO_PORT:-8766}` on host
  loopback only so `HostGuard` matches the browser's `Host` header verbatim.
- Sets `COMICSOL_STUDIO_HOST=0.0.0.0` + `COMICSOL_STUDIO_ALLOW_BRIDGE_BIND=1` inside the
  container so bridge-forwarded traffic reaches the listener while ordinary local runs stay
  loopback-only.
- Explicitly forwards optional `.env` values (`COMICSOL_STUDIO_PUBLIC_ORIGIN`, `OPENAI_API_KEY`,
  `ANTHROPIC_API_KEY`, `COMICSOL_STUDIO_OPENAI_IMAGE_MODEL`, `COMICSOL_STUDIO_OPENAI_TEXT_MODEL`,
  `COMICSOL_STUDIO_ANTHROPIC_TEXT_MODEL`) with empty defaults that Studio treats as unset.
- Enforces `no-new-privileges:true`, `cap_drop: [ALL]`, `pids_limit: 256`, `mem_limit: 2g`,
  and `cpus: 2.0`.
- Uses the native zero-Python `HEALTHCHECK`: `/usr/local/bin/comicsol-studio healthcheck`.

## Authentication and bridge security

- `HostGuard` rejects any foreign `Host` header with HTTP `400`.
- `LoginGuard` enforces single-creator PBKDF2-HMAC-SHA256 authentication in
  `/var/lib/comicsol-studio/login.sqlite3` and never trusts `X-Forwarded-For` or `Forwarded`.

Configure owner login inside the persistent volume (required before setting
`COMICSOL_STUDIO_PUBLIC_ORIGIN`):

```bash
docker compose -f compose.yaml run --rm comicsol-studio \
  /usr/local/bin/comicsol-studio --data-root /var/lib/comicsol-studio --set-login
```

## Architecture Support

- **Linux `amd64` (`x86_64`)**: Verified via GitHub Actions `docker-smoke` (`ubuntu-latest`).
- **Linux `arm64` (`aarch64`)**: Verified locally on Oracle ARM64 Ubuntu 24.04 VPS.
- Ensure `engine/comic-sol` matches the target container architecture (`uname -m`).
