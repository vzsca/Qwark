use std::{
    collections::VecDeque,
    num::NonZeroU32,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use ring::{
    pbkdf2,
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use thiserror::Error;

const PASSWORD_ITERATIONS: u32 = 600_000;
const PASSWORD_SALT_BYTES: usize = 16;
const TOKEN_BYTES: usize = 32;
const SESSION_SECONDS: i64 = 30 * 24 * 60 * 60;
const LOGIN_WINDOW: Duration = Duration::from_secs(5 * 60);
const MAX_LOGIN_FAILURES: usize = 5;

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("secure random generator unavailable")]
    Random,
    #[error("local account has already been created")]
    AlreadyConfigured,
    #[error("local account is not configured")]
    NotConfigured,
    #[error("invalid username, display name or password")]
    InvalidInput,
    #[error("invalid username or password")]
    InvalidCredentials,
    #[error("login temporarily rate limited")]
    RateLimited,
    #[error("authentication state unavailable")]
    Unavailable,
}

#[derive(Clone, Debug)]
pub struct AuthCredentials {
    pub token: String,
    pub csrf_token: String,
    pub username: String,
    pub display_name: String,
    pub expires_in_seconds: u64,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct AuthIdentity {
    pub username: String,
    pub display_name: String,
    pub csrf_token: String,
}

#[derive(Clone)]
pub struct LocalAuth {
    connection: Arc<Mutex<Connection>>,
    failures: Arc<Mutex<VecDeque<Instant>>>,
}

impl LocalAuth {
    pub fn open(database: &Path) -> Result<Self, AuthError> {
        let connection = Connection::open(database)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             PRAGMA foreign_keys=ON;
             CREATE TABLE IF NOT EXISTS local_account (
                singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                username TEXT NOT NULL UNIQUE,
                display_name TEXT NOT NULL,
                salt BLOB NOT NULL,
                password_hash BLOB NOT NULL,
                created_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS local_sessions (
                token_hash BLOB PRIMARY KEY,
                csrf_hash BLOB NOT NULL,
                expires_at INTEGER NOT NULL,
                created_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_local_sessions_expiry ON local_sessions(expires_at);",
        )?;
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
            failures: Arc::new(Mutex::new(VecDeque::new())),
        })
    }

    pub fn setup_required(&self) -> Result<bool, AuthError> {
        let connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
        let exists: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM local_account WHERE singleton=1)",
            [],
            |row| row.get(0),
        )?;
        Ok(!exists)
    }

    pub fn register(
        &self,
        username: &str,
        display_name: &str,
        password: &str,
    ) -> Result<AuthCredentials, AuthError> {
        let username = username.trim().to_ascii_lowercase();
        let display_name = display_name.trim();
        if !(3..=32).contains(&username.len())
            || !username.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
            })
            || display_name.is_empty()
            || display_name.chars().count() > 64
            || password.chars().count() < 12
            || password.len() > 1024
        {
            return Err(AuthError::InvalidInput);
        }
        {
            let connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
            let exists: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM local_account WHERE singleton=1)",
                [],
                |row| row.get(0),
            )?;
            if exists {
                return Err(AuthError::AlreadyConfigured);
            }
        }

        let mut salt = [0u8; PASSWORD_SALT_BYTES];
        SystemRandom::new()
            .fill(&mut salt)
            .map_err(|_| AuthError::Random)?;
        let password_hash = hash_password(password, &salt);
        {
            let mut connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let exists: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM local_account WHERE singleton=1)",
                [],
                |row| row.get(0),
            )?;
            if exists {
                return Err(AuthError::AlreadyConfigured);
            }
            transaction.execute(
                "INSERT INTO local_account(singleton,username,display_name,salt,password_hash,created_at) VALUES(1,?1,?2,?3,?4,?5)",
                params![username, display_name, salt.as_slice(), password_hash.as_slice(), now_unix()],
            )?;
            transaction.commit()?;
        }
        self.create_session(username, display_name.to_owned())
    }

    pub fn login(&self, username: &str, password: &str) -> Result<AuthCredentials, AuthError> {
        let username = username.trim().to_ascii_lowercase();

        // Keep the rate-limit lock through verification so parallel requests
        // cannot all pass the threshold check before recording their failures.
        let mut failures = self.failures.lock().map_err(|_| AuthError::Unavailable)?;
        while failures
            .front()
            .is_some_and(|time| time.elapsed() >= LOGIN_WINDOW)
        {
            failures.pop_front();
        }
        if failures.len() >= MAX_LOGIN_FAILURES {
            return Err(AuthError::RateLimited);
        }

        let account = {
            let connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
            connection.query_row(
                "SELECT username,display_name,salt,password_hash FROM local_account WHERE singleton=1",
                [],
                |row| Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,row.get::<_,Vec<u8>>(2)?,row.get::<_,Vec<u8>>(3)?)),
            ).optional()?
        }.ok_or(AuthError::NotConfigured)?;

        if password.is_empty() || password.len() > 1024 {
            failures.push_back(Instant::now());
            return Err(AuthError::InvalidCredentials);
        }

        let candidate = hash_password(password, &account.2);
        if account.0 != username || !constant_time_eq(&candidate, &account.3) {
            failures.push_back(Instant::now());
            return Err(AuthError::InvalidCredentials);
        }

        failures.clear();
        drop(failures);
        self.create_session(account.0, account.1)
    }

    fn create_session(
        &self,
        username: String,
        display_name: String,
    ) -> Result<AuthCredentials, AuthError> {
        let token = random_hex(TOKEN_BYTES)?;
        let csrf_token = csrf_for_token(&token);
        let token_hash = digest(token.as_bytes());
        let csrf_hash = digest(csrf_token.as_bytes());
        let expires_at = now_unix() + SESSION_SECONDS;
        let connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
        connection.execute(
            "INSERT INTO local_sessions(token_hash,csrf_hash,expires_at,created_at) VALUES(?1,?2,?3,?4)",
            params![token_hash.as_slice(), csrf_hash.as_slice(), expires_at, now_unix()],
        )?;
        Ok(AuthCredentials {
            token,
            csrf_token,
            username,
            display_name,
            expires_in_seconds: SESSION_SECONDS as u64,
        })
    }

    pub fn validate(&self, token: &str, csrf: Option<&str>) -> bool {
        if token.len() != TOKEN_BYTES * 2 {
            return false;
        }
        let Ok(connection) = self.connection.lock() else {
            return false;
        };
        let row = connection
            .query_row(
                "SELECT csrf_hash,expires_at FROM local_sessions WHERE token_hash=?1",
                params![digest(token.as_bytes()).as_slice()],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional();
        let Ok(Some((csrf_hash, expires_at))) = row else {
            return false;
        };
        if expires_at <= now_unix() {
            let _ = connection.execute(
                "DELETE FROM local_sessions WHERE token_hash=?1",
                params![digest(token.as_bytes()).as_slice()],
            );
            return false;
        }
        csrf.is_none_or(|value| constant_time_eq(&digest(value.as_bytes()), &csrf_hash))
    }

    pub fn identity(&self, token: &str) -> Result<AuthIdentity, AuthError> {
        if !self.validate(token, None) {
            return Err(AuthError::InvalidCredentials);
        }
        let csrf_token = csrf_for_token(token);
        let connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
        connection
            .query_row(
                "SELECT a.username,a.display_name FROM local_account a WHERE a.singleton=1",
                [],
                |row| {
                    Ok(AuthIdentity {
                        username: row.get(0)?,
                        display_name: row.get(1)?,
                        csrf_token,
                    })
                },
            )
            .map_err(AuthError::from)
    }

    pub fn actor_id(&self, token: &str) -> Option<String> {
        if !self.validate(token, None) {
            return None;
        }
        let connection = self.connection.lock().ok()?;
        connection
            .query_row(
                "SELECT username FROM local_account WHERE singleton=1",
                [],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .map(|username| format!("operator:{username}"))
    }

    pub fn revoke(&self, token: &str) -> bool {
        self.connection
            .lock()
            .ok()
            .and_then(|connection| {
                connection
                    .execute(
                        "DELETE FROM local_sessions WHERE token_hash=?1",
                        params![digest(token.as_bytes()).as_slice()],
                    )
                    .ok()
            })
            .is_some_and(|changed| changed > 0)
    }
}

fn hash_password(password: &str, salt: &[u8]) -> [u8; 32] {
    let mut output = [0u8; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(PASSWORD_ITERATIONS).expect("nonzero PBKDF2 iteration count"),
        salt,
        password.as_bytes(),
        &mut output,
    );
    output
}

fn random_hex(bytes: usize) -> Result<String, AuthError> {
    let mut value = vec![0u8; bytes];
    SystemRandom::new()
        .fill(&mut value)
        .map_err(|_| AuthError::Random)?;
    Ok(encode_hex(&value))
}

fn csrf_for_token(token: &str) -> String {
    let mut input = b"qwark-csrf-v1:".to_vec();
    input.extend_from_slice(token.as_bytes());
    encode_hex(&digest(&input))
}

fn encode_hex(value: &[u8]) -> String {
    value.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn digest(value: &[u8]) -> [u8; 32] {
    Sha256::digest(value).into()
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn registration_is_one_time_and_sessions_survive_reopen() {
        let path =
            std::env::temp_dir().join(format!("qwark-auth-{}.sqlite3", random_hex(8).unwrap()));
        let auth = LocalAuth::open(&path).unwrap();
        assert!(auth.setup_required().unwrap());
        let credentials = auth
            .register("Owner_1", "Local Owner", "a-very-long-local-password")
            .unwrap();
        assert!(!auth.setup_required().unwrap());
        assert_eq!(
            auth.register("other", "Other", "a-very-long-local-password")
                .unwrap_err()
                .to_string(),
            "local account has already been created"
        );
        assert!(auth.validate(&credentials.token, Some(&credentials.csrf_token)));
        drop(auth);
        let reopened = LocalAuth::open(&path).unwrap();
        assert!(reopened.validate(&credentials.token, None));
        assert!(reopened.revoke(&credentials.token));
        assert!(!reopened.validate(&credentials.token, None));
        drop(reopened);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = fs::remove_file(path.with_extension("sqlite3-shm"));
    }

    #[test]
    fn login_checks_password_and_rate_limits() {
        let path =
            std::env::temp_dir().join(format!("qwark-auth-{}.sqlite3", random_hex(8).unwrap()));
        let auth = LocalAuth::open(&path).unwrap();
        auth.register("owner", "Owner", "correct-horse-battery-staple")
            .unwrap();
        assert!(matches!(
            auth.login("owner", "incorrect-password"),
            Err(AuthError::InvalidCredentials)
        ));
        assert!(auth.login("owner", "correct-horse-battery-staple").is_ok());
        drop(auth);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = fs::remove_file(path.with_extension("sqlite3-shm"));
    }

    #[test]
    fn login_rate_limit_cannot_be_bypassed_by_parallel_attempts() {
        let path =
            std::env::temp_dir().join(format!("qwark-auth-{}.sqlite3", random_hex(8).unwrap()));
        let auth = LocalAuth::open(&path).unwrap();
        auth.register("owner", "Owner", "correct-horse-battery-staple")
            .unwrap();

        let attempts = (0..12)
            .map(|_| {
                let auth = auth.clone();
                std::thread::spawn(move || auth.login("owner", "wrong-password"))
            })
            .collect::<Vec<_>>();
        let results = attempts
            .into_iter()
            .map(|attempt| attempt.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(AuthError::InvalidCredentials)))
                .count(),
            MAX_LOGIN_FAILURES
        );
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(AuthError::RateLimited)))
                .count(),
            12 - MAX_LOGIN_FAILURES
        );
        assert!(matches!(
            auth.login("owner", "correct-horse-battery-staple"),
            Err(AuthError::RateLimited)
        ));

        drop(auth);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = fs::remove_file(path.with_extension("sqlite3-shm"));
    }

    #[test]
    fn sessions_validate_csrf_and_reject_revoked_tokens() {
        let path =
            std::env::temp_dir().join(format!("qwark-auth-{}.sqlite3", random_hex(8).unwrap()));
        let auth = LocalAuth::open(&path).unwrap();
        let credentials = auth
            .register("owner", "Owner", "correct-horse-battery-staple")
            .unwrap();

        assert!(auth.validate(&credentials.token, None));
        assert!(auth.validate(&credentials.token, Some(&credentials.csrf_token)));
        assert!(!auth.validate(&credentials.token, Some("incorrect-csrf-token")));
        let first_identity = auth.identity(&credentials.token).unwrap();
        let second_identity = auth.identity(&credentials.token).unwrap();
        assert_eq!(first_identity.csrf_token, second_identity.csrf_token);
        assert!(auth.validate(
            &credentials.token,
            Some(&first_identity.csrf_token)
        ));
        assert!(auth.revoke(&credentials.token));
        assert!(!auth.validate(&credentials.token, None));

        drop(auth);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = fs::remove_file(path.with_extension("sqlite3-shm"));
    }
}
