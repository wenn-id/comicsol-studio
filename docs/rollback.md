# Rollback Procedure

Because the Rust backend preserves **100% SQLite schema compatibility (version `1`)** and the
exact project filesystem layout (`<data_root>/projects/<id>/<engine_dir>`), rolling back to the
previous Python release (`c9f98c315d29a44a740672799129c0f04e8234e3`) is safe and non-destructive.

## Rollback Steps (systemd / Bare-Metal VPS)

1. Stop the Rust service:
   ```bash
   sudo systemctl stop comicsol-studio
   ```
2. Back up the current data root before switching binaries (see [backup-restore.md](backup-restore.md)).
3. Check out the previous verified release commit in `/opt/comicsol-studio` (or restore the
   previous container image tag):
   ```bash
   cd /opt/comicsol-studio
   sudo git checkout c9f98c315d29a44a740672799129c0f04e8234e3
   ```
4. Restore the previous unit file (`deploy/comicsol-studio.service`), reload systemd, and start:
   ```bash
   sudo cp /opt/comicsol-studio/deploy/comicsol-studio.service /etc/systemd/system/
   sudo systemctl daemon-reload
   sudo systemctl start comicsol-studio
   ```
5. Verify `curl -fsS http://127.0.0.1:8766/healthz` and confirm existing projects and login
   credentials continue to work without re-entering data.

## Rollback Steps (Docker)

1. Stop the running Rust container:
   ```bash
   docker compose -f compose.yaml down
   ```
2. Re-tag or reference the previously built image (e.g., `comicsol-studio:prev`) while keeping
   the same `comicsol_studio_data` volume mounted at `/var/lib/comicsol-studio`.
3. Start the container and confirm `/healthz`, `/login`, and `/api/projects`.

## Compatibility Guarantee

- `studio.sqlite3` remains at `meta.schema = '1'` with identical table/index definitions.
- `login.sqlite3` uses identical PBKDF2-HMAC-SHA256 (600,000 iterations) hashes and SHA-256
  session hashes.
- `meta.csrf_secret` format (64-char hex) is unchanged.
- No manual database downgrade SQL is required.
