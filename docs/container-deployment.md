# Container deployment for Comic Sol Studio

Comic Sol Studio runs as a single-creator FastAPI application backed by the
pinned native Rust+Blood `comic-sol` binary (`ENGINE_COMMIT`).

## Build the image

Place the compiled native `comic-sol` binary (built from `wenn-id/comicsol` at
the commit pinned in `ENGINE_COMMIT` for your target Linux architecture) at
`engine/comic-sol` in the repository root, then build:

```bash
mkdir -p engine
cp /path/to/comic-sol engine/comic-sol
chmod 0755 engine/comic-sol
docker build -t comicsol-studio:local .
```

The image runs as non-root user `comicsol` (uid `10001`), installs no Python
engine (`comic_sol_product`) and no legacy backend (`comic_sol_web`), and
verifies `/usr/local/bin/comic-sol --version` during the build.

## Run with Docker Compose (host loopback)

```bash
docker compose up -d
curl -fsS http://127.0.0.1:8766/healthz
```

`docker-compose.yml` publishes the container port **only** on host loopback
(`127.0.0.1:8766:8766`). Inside the container, Studio binds `0.0.0.0:8766` via
the explicit opt-in `COMICSOL_STUDIO_ALLOW_BRIDGE_BIND=1` so traffic forwarded
across the Docker bridge reaches the server while ordinary local runs remain
strictly loopback-only.

## Authentication and bridge security

- `HostGuard` restricts every HTTP request to loopback `Host` values
  (`127.0.0.1`, `localhost`, `[::1]`, plus the configured port) and
  `COMICSOL_STUDIO_PUBLIC_ORIGIN` when configured. Foreign `Host` headers
  receive HTTP `400`.
- `LoginGuard` enforces single-creator password authentication stored as salted
  PBKDF2-SHA256 hashes in `/var/lib/comicsol-studio/login.sqlite3`. It does not
  trust `X-Forwarded-For` or `Forwarded` headers, so another container on the
  bridge cannot bypass sign-in.

To enable password login in the container volume (required before setting
`COMICSOL_STUDIO_PUBLIC_ORIGIN`):

```bash
docker compose run --rm comicsol-studio \
  python -m comicsol_studio --data-root /var/lib/comicsol-studio --set-login
```

Open `http://127.0.0.1:8766/studio/` (or your `COMICSOL_STUDIO_PUBLIC_ORIGIN`
behind TLS/Cloudflare Tunnel) and sign in.

## Backup, restore, and upgrades

All mutable state lives in the `/var/lib/comicsol-studio` volume
(`studio.sqlite3`, `login.sqlite3`, `projects/`, `staging/`, `exports/`,
`trash/`):

1. Stop the container (`docker compose stop`) before taking a file-level backup
   of the volume so SQLite WAL state and project files stay consistent.
2. To upgrade, rebuild with the updated `engine/comic-sol` matching
   `ENGINE_COMMIT`, recreate the container (`docker compose up -d --build`),
   and confirm `/healthz` returns `{"status":"ok"}`.
3. After restoring a backup containing `login.sqlite3`, re-run `--set-login` to
   revoke any previously issued sessions.
