//! Durable Studio state in one SQLite file: projects, idempotency, runs, and activity.
//!
//! Preserves 100% binary schema compatibility with Python-created `studio.sqlite3`
//! databases (schema version 1).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::Value;

use crate::error::StudioError;

const MIGRATIONS: &[&[&str]] = &[&[
    r#"
    CREATE TABLE projects (
        id TEXT PRIMARY KEY,
        storage_name TEXT NOT NULL UNIQUE,
        title TEXT NOT NULL,
        created_at REAL NOT NULL,
        updated_at REAL NOT NULL,
        revision INTEGER NOT NULL CHECK (revision >= 1),
        fingerprint TEXT NOT NULL
    )
    "#,
    r#"
    CREATE TABLE creations (
        idempotency_key TEXT PRIMARY KEY,
        project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE
    )
    "#,
    r#"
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
    )
    "#,
    "CREATE INDEX runs_project ON runs (project_id, created_at)",
    r#"
    CREATE TABLE events (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
        at REAL NOT NULL,
        kind TEXT NOT NULL,
        message TEXT NOT NULL,
        data TEXT
    )
    "#,
    "CREATE INDEX events_project ON events (project_id, id)",
]];

pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
    })
}

#[derive(Debug, Clone)]
pub struct ProjectRow {
    pub id: String,
    pub storage_name: String,
    pub title: String,
    pub created_at: f64,
    pub updated_at: f64,
    pub revision: i64,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRecord {
    pub id: String,
    pub project_id: String,
    pub kind: String,
    pub subject: String,
    pub provider: String,
    pub status: String,
    pub message: Option<String>,
    pub result: Option<Value>,
    pub created_at: f64,
    pub updated_at: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct StudioEvent {
    pub id: i64,
    pub at: f64,
    pub kind: String,
    pub message: String,
    pub data: Option<Value>,
}

#[derive(Clone)]
pub struct Store {
    path: PathBuf,
    clock: Clock,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StudioError> {
        Self::open_with_clock(path, system_clock())
    }

    pub fn open_with_clock(path: impl AsRef<Path>, clock: Clock) -> Result<Self, StudioError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                StudioError::internal(format!("failed to create database directory: {e}"))
            })?;
        }
        let store = Self { path, clock };
        let conn = store.connect()?;
        conn.execute_batch("PRAGMA journal_mode=WAL;")
            .map_err(db_err)?;
        conn.execute_batch("CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT);")
            .map_err(db_err)?;

        let current: usize = conn
            .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |row| {
                row.get::<_, String>(0)
            })
            .optional()
            .map_err(db_err)?
            .map(|raw| {
                raw.parse::<usize>()
                    .map_err(|_| StudioError::internal("corrupt Studio database schema version"))
            })
            .transpose()?
            .unwrap_or(0);

        if current > MIGRATIONS.len() {
            return Err(StudioError::internal(
                "the Studio database was written by a newer Studio",
            ));
        }

        for (idx, statements) in MIGRATIONS.iter().enumerate().skip(current) {
            conn.execute_batch("BEGIN IMMEDIATE;").map_err(db_err)?;
            let apply = (|| -> Result<(), rusqlite::Error> {
                for stmt in *statements {
                    conn.execute(stmt, [])?;
                }
                conn.execute(
                    "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema', ?1)",
                    params![(idx + 1).to_string()],
                )?;
                Ok(())
            })();
            match apply {
                Ok(()) => conn.execute_batch("COMMIT;").map_err(db_err)?,
                Err(err) => {
                    let _ = conn.execute_batch("ROLLBACK;");
                    return Err(db_err(err));
                }
            }
        }

        // A process that stopped mid-run leaves nothing running behind it.
        conn.execute(
            "UPDATE runs SET status = 'failed', message = ?1, updated_at = ?2 \
             WHERE status IN ('queued', 'running')",
            params!["Studio stopped before this finished.", (store.clock)()],
        )
        .map_err(db_err)?;

        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn now(&self) -> f64 {
        (self.clock)()
    }

    pub fn connect(&self) -> Result<Connection, StudioError> {
        let conn = Connection::open(&self.path).map_err(db_err)?;
        conn.busy_timeout(Duration::from_secs(30)).map_err(db_err)?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")
            .map_err(db_err)?;
        Ok(conn)
    }

    pub fn transaction<T, F>(&self, f: F) -> Result<T, StudioError>
    where
        F: FnOnce(&Connection) -> Result<T, StudioError>,
    {
        let conn = self.connect()?;
        conn.execute_batch("BEGIN IMMEDIATE;").map_err(db_err)?;
        match f(&conn) {
            Ok(val) => {
                conn.execute_batch("COMMIT;").map_err(db_err)?;
                Ok(val)
            }
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(err)
            }
        }
    }

    // meta -----------------------------------------------------------------

    pub fn meta(&self, key: &str) -> Result<Option<String>, StudioError> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(db_err)
    }

    /// Store `value` unless the key already exists; return the stored value.
    pub fn set_meta_once(&self, key: &str, value: &str) -> Result<String, StudioError> {
        self.transaction(|conn| {
            conn.execute(
                "INSERT OR IGNORE INTO meta (key, value) VALUES (?1, ?2)",
                params![key, value],
            )
            .map_err(db_err)?;
            conn.query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get::<_, String>(0),
            )
            .map_err(db_err)
        })
    }

    // projects -------------------------------------------------------------

    pub fn get_project(&self, project_id: &str) -> Result<Option<ProjectRow>, StudioError> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT id, storage_name, title, created_at, updated_at, revision, fingerprint \
             FROM projects WHERE id = ?1",
            params![project_id],
            row_to_project,
        )
        .optional()
        .map_err(db_err)
    }

    pub fn list_projects(&self) -> Result<Vec<ProjectRow>, StudioError> {
        let conn = self.connect()?;
        let mut stmt = conn
            .prepare(
                "SELECT id, storage_name, title, created_at, updated_at, revision, fingerprint \
                 FROM projects ORDER BY updated_at DESC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], row_to_project)
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }

    pub fn existing_creation(&self, key: &str) -> Result<Option<String>, StudioError> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT project_id FROM creations WHERE idempotency_key = ?1",
            params![key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(db_err)
    }

    pub fn register_project(
        &self,
        project_id: &str,
        storage_name: &str,
        title: &str,
        fingerprint: &str,
        idempotency_key: Option<&str>,
    ) -> Result<String, StudioError> {
        let now = self.now();
        self.transaction(|conn| {
            if let Some(key) = idempotency_key
                && let Some(existing) = conn
                    .query_row(
                        "SELECT project_id FROM creations WHERE idempotency_key = ?1",
                        params![key],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(db_err)?
            {
                return Ok(existing);
            }
            conn.execute(
                "INSERT INTO projects (id, storage_name, title, created_at, updated_at, \
                 revision, fingerprint) VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)",
                params![project_id, storage_name, title, now, now, fingerprint],
            )
            .map_err(db_err)?;
            if let Some(key) = idempotency_key {
                conn.execute(
                    "INSERT INTO creations (idempotency_key, project_id) VALUES (?1, ?2)",
                    params![key, project_id],
                )
                .map_err(db_err)?;
            }
            Ok(project_id.to_string())
        })
    }

    pub fn sync_fingerprint(
        &self,
        project_id: &str,
        fingerprint: &str,
    ) -> Result<i64, StudioError> {
        let now = self.now();
        self.transaction(|conn| {
            let row = conn
                .query_row(
                    "SELECT revision, fingerprint FROM projects WHERE id = ?1",
                    params![project_id],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()
                .map_err(db_err)?;
            let Some((revision, current_fp)) = row else {
                return Err(StudioError::not_found("project"));
            };
            if current_fp == fingerprint {
                return Ok(revision);
            }
            let next_rev = revision + 1;
            conn.execute(
                "UPDATE projects SET revision = ?1, fingerprint = ?2, updated_at = ?3 WHERE id = ?4",
                params![next_rev, fingerprint, now, project_id],
            )
            .map_err(db_err)?;
            Ok(next_rev)
        })
    }

    pub fn rename_project(&self, project_id: &str, title: &str) -> Result<(), StudioError> {
        let now = self.now();
        self.transaction(|conn| {
            conn.execute(
                "UPDATE projects SET title = ?1, revision = revision + 1, updated_at = ?2 WHERE id = ?3",
                params![title, now, project_id],
            )
            .map_err(db_err)?;
            Ok(())
        })
    }

    pub fn delete_project(&self, project_id: &str) -> Result<(), StudioError> {
        self.transaction(|conn| {
            conn.execute("DELETE FROM projects WHERE id = ?1", params![project_id])
                .map_err(db_err)?;
            Ok(())
        })
    }

    // events ---------------------------------------------------------------

    pub fn add_event(
        &self,
        project_id: &str,
        kind: &str,
        message: &str,
        data: Option<&Value>,
    ) -> Result<(), StudioError> {
        let serialized = data
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| StudioError::internal(format!("failed to serialize event data: {e}")))?;
        let now = self.now();
        self.transaction(|conn| {
            conn.execute(
                "INSERT INTO events (project_id, at, kind, message, data) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![project_id, now, kind, message, serialized],
            )
            .map_err(db_err)?;
            Ok(())
        })
    }

    pub fn events(
        &self,
        project_id: &str,
        after: i64,
        limit: usize,
    ) -> Result<Vec<StudioEvent>, StudioError> {
        let conn = self.connect()?;
        let mut stmt = conn
            .prepare(
                "SELECT id, at, kind, message, data FROM events \
                 WHERE project_id = ?1 AND id > ?2 ORDER BY id DESC LIMIT ?3",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![project_id, after, limit as i64], |row| {
                let raw_data: Option<String> = row.get(4)?;
                let parsed = raw_data
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok());
                Ok(StudioEvent {
                    id: row.get(0)?,
                    at: row.get(1)?,
                    kind: row.get(2)?,
                    message: row.get(3)?,
                    data: parsed,
                })
            })
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }

    // runs -----------------------------------------------------------------

    pub fn create_run(
        &self,
        run_id: &str,
        project_id: &str,
        kind: &str,
        subject: &str,
        provider: &str,
    ) -> Result<RunRecord, StudioError> {
        let now = self.now();
        self.transaction(|conn| {
            let active: Option<String> = conn
                .query_row(
                    "SELECT id FROM runs WHERE project_id = ?1 AND kind = ?2 AND subject = ?3 \
                     AND status IN ('queued', 'running')",
                    params![project_id, kind, subject],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if let Some(existing_id) = active {
                return query_run(conn, &existing_id)?.ok_or_else(|| StudioError::not_found("run"));
            }
            if matches!(kind, "render" | "render-batch") {
                let overlap: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM runs WHERE project_id = ?1 \
                         AND kind IN ('render', 'render-batch') \
                         AND status IN ('queued', 'running') \
                         AND (kind = 'render-batch' OR ?2 = 'render-batch')",
                        params![project_id, kind],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;
                if overlap.is_some() {
                    return Err(StudioError::conflict(
                        "render_busy",
                        "Wait for the current renders before starting another batch or image.",
                        None::<String>,
                    ));
                }
            }
            conn.execute(
                "INSERT INTO runs (id, project_id, kind, subject, provider, status, \
                 created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, 'queued', ?6, ?7)",
                params![run_id, project_id, kind, subject, provider, now, now],
            )
            .map_err(db_err)?;
            query_run(conn, run_id)?.ok_or_else(|| StudioError::not_found("run"))
        })
    }

    pub fn update_run(
        &self,
        run_id: &str,
        status: &str,
        message: Option<&str>,
        result: Option<&Value>,
    ) -> Result<(), StudioError> {
        let serialized = result
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| StudioError::internal(format!("failed to serialize run result: {e}")))?;
        let now = self.now();
        self.transaction(|conn| {
            conn.execute(
                "UPDATE runs SET status = ?1, message = ?2, result = ?3, updated_at = ?4 \
                 WHERE id = ?5",
                params![status, message, serialized, now, run_id],
            )
            .map_err(db_err)?;
            Ok(())
        })
    }

    pub fn run(&self, run_id: &str) -> Result<Option<RunRecord>, StudioError> {
        let conn = self.connect()?;
        query_run(&conn, run_id)
    }

    pub fn runs(&self, project_id: &str, limit: usize) -> Result<Vec<RunRecord>, StudioError> {
        let conn = self.connect()?;
        let mut stmt = conn
            .prepare("SELECT id FROM runs WHERE project_id = ?1 ORDER BY created_at DESC LIMIT ?2")
            .map_err(db_err)?;
        let ids: Vec<String> = stmt
            .query_map(params![project_id, limit as i64], |row| row.get(0))
            .map_err(db_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_err)?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(rec) = query_run(&conn, &id)? {
                out.push(rec);
            }
        }
        Ok(out)
    }
}

fn row_to_project(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProjectRow> {
    Ok(ProjectRow {
        id: row.get(0)?,
        storage_name: row.get(1)?,
        title: row.get(2)?,
        created_at: row.get(3)?,
        updated_at: row.get(4)?,
        revision: row.get(5)?,
        fingerprint: row.get(6)?,
    })
}

fn query_run(conn: &Connection, run_id: &str) -> Result<Option<RunRecord>, StudioError> {
    conn.query_row(
        "SELECT id, project_id, kind, subject, provider, status, message, result, \
         created_at, updated_at FROM runs WHERE id = ?1",
        params![run_id],
        |row| {
            let raw_result: Option<String> = row.get(7)?;
            let parsed = raw_result
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok());
            Ok(RunRecord {
                id: row.get(0)?,
                project_id: row.get(1)?,
                kind: row.get(2)?,
                subject: row.get(3)?,
                provider: row.get(4)?,
                status: row.get(5)?,
                message: row.get(6)?,
                result: parsed,
                created_at: row.get(8)?,
                updated_at: row.get(9)?,
            })
        },
    )
    .optional()
    .map_err(db_err)
}

fn db_err(err: rusqlite::Error) -> StudioError {
    StudioError::internal(format!("database error: {err}"))
}
