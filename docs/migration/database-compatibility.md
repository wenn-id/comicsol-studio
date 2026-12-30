# Database Compatibility Specification

Comic Sol Studio stores durable workspace metadata in two SQLite files under `COMICSOL_STUDIO_DATA_ROOT`. The Rust backend uses `rusqlite` with bundled SQLite 3 and preserves **100% binary schema and data compatibility** with databases created by the Python backend (schema version `1`) — no destructive migration is required, and existing databases can be opened directly by Rust or rolled back cleanly to Python.

## 1. `<data_root>/studio.sqlite3`

### Connection & PRAGMA Settings
- Journal mode: `PRAGMA journal_mode=WAL` (set once at startup)
- Foreign keys: `PRAGMA foreign_keys=ON` (set on every connection)
- Busy timeout: `30000` ms (`busy_timeout(Duration::from_secs(30))`)
- Write transactions: explicit `BEGIN IMMEDIATE` ... `COMMIT` / `ROLLBACK`

### Tables & Indexes (Schema Version `1`)

1. **`meta`**
   ```sql
   CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT);
   ```
   - `schema`: `'1'` (if `> 1`, startup fails closed with `"the Studio database was written by a newer Studio"`)
   - `csrf_secret`: 64-character lowercase hex (32 random bytes), inserted once via `INSERT OR IGNORE`

2. **`projects`**
   ```sql
   CREATE TABLE projects (
       id TEXT PRIMARY KEY,
       storage_name TEXT NOT NULL UNIQUE,
       title TEXT NOT NULL,
       created_at REAL NOT NULL,
       updated_at REAL NOT NULL,
       revision INTEGER NOT NULL CHECK (revision >= 1),
       fingerprint TEXT NOT NULL
   );
   ```
   - `id`: 24-character lowercase hex (`12` random bytes)
   - `storage_name`: POSIX relative path `<project_id>/<engine_dir_name>` under `<data_root>/projects/`
   - `created_at`, `updated_at`: Unix epoch seconds as `REAL` (`f64`)
   - `revision`: monotonically increasing positive integer (`>= 1`)
   - `fingerprint`: 64-character SHA-256 hex digest of project regular files (excluding `.comic-sol.lock*` and `logs/transactions/*`)

3. **`creations`**
   ```sql
   CREATE TABLE creations (
       idempotency_key TEXT PRIMARY KEY,
       project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE
   );
   ```
   - `idempotency_key`: canonical lowercase hyphenated UUID string

4. **`runs`**
   ```sql
   CREATE TABLE runs (
       id TEXT PRIMARY KEY,
       project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
       kind TEXT NOT NULL,
       subject TEXT NOT NULL,
       provider TEXT NOT NULL,
       status TEXT NOT NULL,
       message TEXT,
       result TEXT,
       created_at REAL NOT NULL,
       updated_at REAL NOT NULL
   );
   CREATE INDEX runs_project ON runs (project_id, created_at);
   ```
   - On startup, any row with `status IN ('queued', 'running')` is marked `status = 'failed'`, `message = 'Studio stopped before this finished.'`, `updated_at = now`.
   - `result`: `NULL` or sorted JSON text.

5. **`events`**
   ```sql
   CREATE TABLE events (
       id INTEGER PRIMARY KEY AUTOINCREMENT,
       project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
       at REAL NOT NULL,
       kind TEXT NOT NULL,
       message TEXT NOT NULL,
       data TEXT
   );
   CREATE INDEX events_project ON events (project_id, id);
   ```

## 2. `<data_root>/login.sqlite3`

### File Permissions & Connection Settings
- Created with mode `0600` on Unix (`OpenOptionsExt::mode(0o600)`).
- Busy timeout: `30000` ms.
- Write transactions: explicit `BEGIN IMMEDIATE` ... `COMMIT` / `ROLLBACK`.

### Tables
```sql
CREATE TABLE IF NOT EXISTS owner (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    username TEXT NOT NULL,
    salt TEXT NOT NULL,
    password_hash TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS sessions (
    token_hash TEXT PRIMARY KEY,
    expires REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS attempts (
    at REAL NOT NULL
);
```

### Cryptographic Format Compatibility
- `salt`: 32-character lowercase hex (`16` random bytes decoded from hex for PBKDF2 salt).
- `password_hash`: 64-character lowercase hex from `PBKDF2-HMAC-SHA256(password.as_bytes(), hex::decode(salt), 600_000, 32)`.
- `token_hash`: 64-character lowercase hex from `SHA-256(cookie_token.as_bytes())`.
- `expires` / `at`: Unix epoch seconds (`f64`).
- Session lifetime: `7 * 24 * 60 * 60` (`604800` s), max 32 retained sessions (`OFFSET 31`).
- Global rate-limit window: `10` attempts per `300` seconds.

## 3. Compatibility & Rollback Verification Plan
- Capture real Python-created `studio.sqlite3` and `login.sqlite3` fixtures in `tests/fixtures/python_compat/` (using non-secret test credentials and a real starter project).
- Verify Rust opens the Python-created databases, validates existing CSRF tokens, validates existing login passwords and session cookies, reads existing projects/events/runs, performs writes, and leaves the schema at version `1` (100% rollback-compatible).
- Verify invalid/future schema version (`schema = '99'`) fails closed at startup without corrupting the database.
