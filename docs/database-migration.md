# Database Migration & Compatibility Guide

## Zero-Migration Drop-In Compatibility

The Rust backend reads and writes the exact SQLite schema (version `1`) established by the
original Python backend for both `<data_root>/studio.sqlite3` and `<data_root>/login.sqlite3`.

No destructive schema conversion or data export/import is required when upgrading an existing
Comic Sol Studio data root from the Python backend to the Rust backend:

- Existing `projects`, `creations`, `runs`, `events`, and `meta` tables remain untouched.
- Existing `meta.csrf_secret` keys remain valid, so browser CSRF tokens survive the upgrade.
- Existing `owner` PBKDF2-HMAC-SHA256 (600,000 iterations) password hashes and active `sessions`
  in `login.sqlite3` remain valid across the upgrade.
- Any runs left in `queued` or `running` state when the previous process stopped are transitioned
  to `failed` (`"Studio stopped before this finished."`) on startup, identical to the Python backend.
- Schema version stays at `1`, enabling clean rollback without database downgrade scripts.

## Pre-Upgrade Safety Procedure

Always back up your data root before upgrading:

### systemd host

```bash
# 1. Stop Studio so SQLite WAL frames flush cleanly
sudo systemctl stop comicsol-studio

# 2. Take a timestamped archive of the entire data root
sudo tar -czf /var/backups/comicsol-studio-$(date +%Y%m%d-%H%M%S).tar.gz \
  -C /var/lib comicsol-studio

# 3. Start the Rust binary against the same data root
sudo systemctl start comicsol-studio
```

### Docker Compose

Keep the existing Compose project name and `comicsol_studio_data` volume definition unchanged so
upgrades attach to the existing data volume, and back up via `--volumes-from` (never a bare
unprefixed volume name or host `/var/lib/comicsol-studio` path):

```bash
# 1. Stop the running Compose service
docker compose -f compose.yaml stop comicsol-studio
CID=$(docker compose -f compose.yaml ps -aq comicsol-studio)
test -n "$CID"

# 2. Archive the container's mounted /var/lib/comicsol-studio volume and verify contents
BACKUP_FILE="comicsol-studio-$(date +%Y%m%d-%H%M%S).tar.gz"
docker run --rm --volumes-from "$CID":ro -v /var/backups:/backup \
  debian:trixie-slim tar -czf "/backup/$BACKUP_FILE" -C /var/lib/comicsol-studio .
tar -tzf "/var/backups/$BACKUP_FILE" | grep -E '^\./(studio\.sqlite3|login\.sqlite3|projects/)'

# 3. Start the upgraded Rust image against the same volume
docker compose -f compose.yaml up -d
```

## Schema Version Guard

If `meta.schema` exceeds the maximum version known to the running binary (`1`), Studio fails closed
at startup (`"the Studio database was written by a newer Studio"`) rather than risking corruption.

See [docs/migration/database-compatibility.md](migration/database-compatibility.md) for the full
table/index/PRAGMA specification and verification tests in `tests/native_engine_and_compat.rs`.
