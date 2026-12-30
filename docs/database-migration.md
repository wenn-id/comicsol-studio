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

```bash
# 1. Stop Studio so SQLite WAL frames flush cleanly
sudo systemctl stop comicsol-studio   # or: docker compose stop

# 2. Take a timestamped archive of the entire data root
sudo tar -czf /var/backups/comicsol-studio-$(date +%Y%m%d-%H%M%S).tar.gz \
  -C /var/lib comicsol-studio

# 3. Start the Rust binary against the same data root
sudo systemctl start comicsol-studio  # or: docker compose up -d
```

## Schema Version Guard

If `meta.schema` exceeds the maximum version known to the running binary (`1`), Studio fails closed
at startup (`"the Studio database was written by a newer Studio"`) rather than risking corruption.

See [docs/migration/database-compatibility.md](migration/database-compatibility.md) for the full
table/index/PRAGMA specification and verification tests in `tests/native_engine_and_compat.rs`.
