//! Single-creator password login and durable, revocable browser sessions.
//!
//! 100% binary-compatible with Python-created `login.sqlite3` databases:
//! PBKDF2-HMAC-SHA256 (600,000 iterations, 16-byte hex salt), SHA-256 hex session hashes.

use std::fs::{self, OpenOptions};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use rand::rngs::OsRng;
use ring::pbkdf2;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use thiserror::Error;

use crate::config::ConfigError;
use crate::database::store::{Clock, system_clock};

pub const AUTH_COOKIE: &str = "comicsol_studio_login";
pub const SESSION_SECONDS: f64 = 7.0 * 24.0 * 60.0 * 60.0;
pub const SESSION_MAX_AGE_SECS: i64 = 7 * 24 * 60 * 60;
pub const PASSWORD_ITERATIONS: u32 = 600_000;
pub const LOGIN_WINDOW: f64 = 5.0 * 60.0;
pub const LOGIN_ATTEMPTS: i64 = 10;

#[derive(Debug, Error)]
pub enum LoginError {
    #[error("too many login attempts in the current window")]
    Throttled,
    #[error("{0}")]
    Config(#[from] ConfigError),
    #[error("login database error: {0}")]
    Database(String),
}

fn derive_password(password: &str, salt_hex: &str) -> Result<String, LoginError> {
    let salt = hex::decode(salt_hex)
        .map_err(|_| LoginError::Database("invalid hex salt in login database".to_string()))?;
    let mut out = [0u8; 32];
    let iterations = NonZeroU32::new(PASSWORD_ITERATIONS).expect("non-zero iterations");
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        iterations,
        &salt,
        password.as_bytes(),
        &mut out,
    );
    Ok(hex::encode(out))
}

fn hash_token(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hex::encode(hasher.finalize())
}

#[derive(Clone)]
pub struct Login {
    path: PathBuf,
    clock: Arc<RwLock<Clock>>,
}

impl Login {
    pub fn open(data_root: impl AsRef<Path>) -> Result<Self, LoginError> {
        Self::open_with_clock(data_root, system_clock())
    }

    pub fn open_with_clock(data_root: impl AsRef<Path>, clock: Clock) -> Result<Self, LoginError> {
        let data_root = data_root.as_ref();
        fs::create_dir_all(data_root)
            .map_err(|e| LoginError::Database(format!("failed to create data root: {e}")))?;
        let path = data_root.join("login.sqlite3");

        // Credentials contain only a salted password hash. Restrict the file at creation.
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(&path)
            .map_err(|e| LoginError::Database(format!("failed to open login database: {e}")))?;

        let login = Self {
            path,
            clock: Arc::new(RwLock::new(clock)),
        };
        let conn = login.connect()?;
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS owner (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                username TEXT NOT NULL, salt TEXT NOT NULL, password_hash TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS sessions (
                token_hash TEXT PRIMARY KEY, expires REAL NOT NULL
            );
            CREATE TABLE IF NOT EXISTS attempts (at REAL NOT NULL);
            "#,
        )
        .map_err(|e| LoginError::Database(e.to_string()))?;
        Ok(login)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn now(&self) -> f64 {
        let guard = self.clock.read().expect("clock lock");
        (*guard)()
    }

    pub fn set_clock(&self, clock: Clock) {
        let mut guard = self.clock.write().expect("clock lock");
        *guard = clock;
    }

    fn connect(&self) -> Result<Connection, LoginError> {
        let conn = Connection::open(&self.path).map_err(|e| LoginError::Database(e.to_string()))?;
        conn.busy_timeout(Duration::from_secs(30))
            .map_err(|e| LoginError::Database(e.to_string()))?;
        Ok(conn)
    }

    pub fn enabled(&self) -> Result<bool, LoginError> {
        let conn = self.connect()?;
        let row = conn
            .query_row("SELECT 1 FROM owner WHERE id = 1", [], |row| {
                row.get::<_, i64>(0)
            })
            .optional()
            .map_err(|e| LoginError::Database(e.to_string()))?;
        Ok(row.is_some())
    }

    pub fn set_credentials(&self, username: &str, password: &str) -> Result<(), LoginError> {
        if username.is_empty() || username != username.trim() || username.chars().count() > 80 {
            return Err(ConfigError::new(
                "Username must contain 1 to 80 characters without outer spaces.",
            )
            .into());
        }
        let pass_len = password.chars().count();
        if !(12..=1024).contains(&pass_len) {
            return Err(ConfigError::new("Use a password with 12 to 1024 characters.").into());
        }
        let mut salt_bytes = [0u8; 16];
        OsRng.fill_bytes(&mut salt_bytes);
        let salt = hex::encode(salt_bytes);
        let password_hash = derive_password(password, &salt)?;

        let conn = self.connect()?;
        conn.execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| LoginError::Database(e.to_string()))?;
        let res = (|| -> Result<(), rusqlite::Error> {
            conn.execute(
                "INSERT OR REPLACE INTO owner VALUES (1, ?1, ?2, ?3)",
                params![username, salt, password_hash],
            )?;
            conn.execute("DELETE FROM sessions", [])?;
            conn.execute("DELETE FROM attempts", [])?;
            Ok(())
        })();
        match res {
            Ok(()) => conn
                .execute_batch("COMMIT;")
                .map_err(|e| LoginError::Database(e.to_string())),
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(LoginError::Database(err.to_string()))
            }
        }
    }

    pub fn authenticate(
        &self,
        username: &str,
        password: &str,
    ) -> Result<Option<String>, LoginError> {
        let now = self.now();
        // Reserve an attempt before doing expensive password work. Global budget.
        let owner: Option<(String, String, String)> = {
            let conn = self.connect()?;
            conn.execute_batch("BEGIN IMMEDIATE;")
                .map_err(|e| LoginError::Database(e.to_string()))?;
            let step = (|| -> Result<Option<(String, String, String)>, LoginError> {
                conn.execute(
                    "DELETE FROM attempts WHERE at <= ?1",
                    params![now - LOGIN_WINDOW],
                )
                .map_err(|e| LoginError::Database(e.to_string()))?;
                let count: i64 = conn
                    .query_row("SELECT COUNT(*) FROM attempts", [], |row| row.get(0))
                    .map_err(|e| LoginError::Database(e.to_string()))?;
                if count >= LOGIN_ATTEMPTS {
                    return Err(LoginError::Throttled);
                }
                conn.execute("INSERT INTO attempts VALUES (?1)", params![now])
                    .map_err(|e| LoginError::Database(e.to_string()))?;
                let row = conn
                    .query_row(
                        "SELECT username, salt, password_hash FROM owner WHERE id = 1",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(|e| LoginError::Database(e.to_string()))?;
                Ok(row)
            })();
            match step {
                Ok(owner) => {
                    conn.execute_batch("COMMIT;")
                        .map_err(|e| LoginError::Database(e.to_string()))?;
                    owner
                }
                Err(err) => {
                    let _ = conn.execute_batch("ROLLBACK;");
                    return Err(err);
                }
            }
        };

        let Some((owner_user, salt, stored_hash)) = owner else {
            return Ok(None);
        };

        let supplied = derive_password(password, &salt)?;
        let valid_user: bool = username.as_bytes().ct_eq(owner_user.as_bytes()).into();
        let valid_pass: bool = supplied.as_bytes().ct_eq(stored_hash.as_bytes()).into();
        if !valid_pass || !valid_user {
            return Ok(None);
        }

        let mut token_bytes = [0u8; 32];
        OsRng.fill_bytes(&mut token_bytes);
        let token = URL_SAFE_NO_PAD.encode(token_bytes);
        let token_digest = hash_token(&token);

        let conn = self.connect()?;
        conn.execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| LoginError::Database(e.to_string()))?;
        let save = (|| -> Result<bool, rusqlite::Error> {
            // A concurrent password reset must not create a session for the old password.
            let current: Option<String> = conn
                .query_row("SELECT password_hash FROM owner WHERE id = 1", [], |r| {
                    r.get(0)
                })
                .optional()?;
            if current.as_deref() != Some(stored_hash.as_str()) {
                return Ok(false);
            }
            conn.execute("DELETE FROM sessions WHERE expires <= ?1", params![now])?;
            // Keep a bounded session history; a fresh login replaces the oldest if full.
            conn.execute(
                "DELETE FROM sessions WHERE token_hash IN \
                 (SELECT token_hash FROM sessions ORDER BY expires DESC LIMIT -1 OFFSET 31)",
                [],
            )?;
            conn.execute(
                "INSERT INTO sessions VALUES (?1, ?2)",
                params![token_digest, now + SESSION_SECONDS],
            )?;
            Ok(true)
        })();
        match save {
            Ok(true) => {
                conn.execute_batch("COMMIT;")
                    .map_err(|e| LoginError::Database(e.to_string()))?;
                Ok(Some(token))
            }
            Ok(false) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Ok(None)
            }
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(LoginError::Database(err.to_string()))
            }
        }
    }

    pub fn valid(&self, token: &str) -> Result<bool, LoginError> {
        if token.is_empty() || token.len() > 128 {
            return Ok(false);
        }
        let conn = self.connect()?;
        let digest = hash_token(token);
        let expires: Option<f64> = conn
            .query_row(
                "SELECT expires FROM sessions WHERE token_hash = ?1",
                params![digest],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| LoginError::Database(e.to_string()))?;
        Ok(matches!(expires, Some(exp) if exp > self.now()))
    }

    pub fn revoke(&self, token: &str) -> Result<(), LoginError> {
        if token.is_empty() {
            return Ok(());
        }
        let conn = self.connect()?;
        conn.execute(
            "DELETE FROM sessions WHERE token_hash = ?1",
            params![hash_token(token)],
        )
        .map_err(|e| LoginError::Database(e.to_string()))?;
        Ok(())
    }
}
