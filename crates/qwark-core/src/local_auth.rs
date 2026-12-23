use std::{
    collections::VecDeque,
    num::NonZeroU32,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ring::{
    aead, pbkdf2,
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::totp;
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
    #[error("two-factor secret encryption or decryption failed")]
    Crypto,
    #[error("local account has already been created")]
    AlreadyConfigured,
    #[error("invalid first-run setup token")]
    InvalidBootstrapToken,
    #[error("local account is not configured")]
    NotConfigured,
    #[error("invalid username, display name or password")]
    InvalidInput,
    #[error("invalid username or password")]
    InvalidCredentials,
    #[error("login temporarily rate limited")]
    RateLimited,
    #[error("two-factor authentication code required")]
    TwoFactorRequired,
    #[error("invalid two-factor authentication code")]
    InvalidTwoFactor,
    #[error("two-factor authentication is already enabled")]
    TwoFactorAlreadyEnabled,
    #[error("authentication state unavailable")]
    Unavailable,
    #[error("a user with this name already exists")]
    UserExists,
    #[error("user not found")]
    UserNotFound,
    #[error("this operation is not available for this account")]
    NotAllowed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Owner,
    Member,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct UserSummary {
    pub username: String,
    pub display_name: String,
    pub role: Role,
    pub disabled: bool,
    pub created_at: i64,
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
    pub role: Role,
    pub csrf_token: String,
}

#[derive(Clone)]
pub struct LocalAuth {
    connection: Arc<Mutex<Connection>>,
    failures: Arc<Mutex<VecDeque<i64>>>,
    bootstrap_token: Arc<Mutex<Option<String>>>,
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
             CREATE TABLE IF NOT EXISTS local_users (
                username TEXT PRIMARY KEY NOT NULL,
                display_name TEXT NOT NULL,
                salt BLOB NOT NULL,
                password_hash BLOB NOT NULL,
                disabled INTEGER NOT NULL DEFAULT 0 CHECK(disabled IN (0, 1)),
                created_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS local_sessions (
                token_hash BLOB PRIMARY KEY,
                csrf_hash BLOB NOT NULL,
                expires_at INTEGER NOT NULL,
                created_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_local_sessions_expiry ON local_sessions(expires_at);
             CREATE TABLE IF NOT EXISTS local_totp (
                singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
                secret BLOB NOT NULL,
                salt BLOB NOT NULL,
                enabled INTEGER NOT NULL CHECK(enabled IN (0, 1)),
                created_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS local_recovery_codes (
                code_hash BLOB PRIMARY KEY,
                created_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS local_login_failures (
                failed_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_local_login_failures_time
                ON local_login_failures(failed_at);",
        )?;
        // Sessions record their user; NULL marks sessions created before
        // multi-user support, which belong to the owner account.
        let has_session_user: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('local_sessions') WHERE name='username')",
            [],
            |row| row.get(0),
        )?;
        if !has_session_user {
            connection.execute("ALTER TABLE local_sessions ADD COLUMN username TEXT", [])?;
        }
        let setup_required: bool = connection.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM local_account WHERE singleton=1)",
            [],
            |row| row.get(0),
        )?;
        let bootstrap_token = setup_required
            .then(|| random_hex(TOKEN_BYTES))
            .transpose()?;
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
            failures: Arc::new(Mutex::new(VecDeque::new())),
            bootstrap_token: Arc::new(Mutex::new(bootstrap_token)),
        })
    }

    fn begin_auth_attempt(&self) -> Result<MutexGuard<'_, VecDeque<i64>>, AuthError> {
        // The mutex serializes attempts within this process; SQLite makes the
        // window survive restarts. The app's process lock prevents parallel Core instances.
        let mut failures = self.failures.lock().map_err(|_| AuthError::Unavailable)?;
        let connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
        let cutoff = now_unix() - LOGIN_WINDOW.as_secs() as i64;
        connection.execute(
            "DELETE FROM local_login_failures WHERE failed_at <= ?1",
            params![cutoff],
        )?;
        let mut statement =
            connection.prepare("SELECT failed_at FROM local_login_failures ORDER BY failed_at")?;
        let rows = statement.query_map([], |row| row.get::<_, i64>(0))?;
        failures.clear();
        for row in rows {
            failures.push_back(row?);
        }
        drop(statement);
        drop(connection);
        if failures.len() >= MAX_LOGIN_FAILURES {
            return Err(AuthError::RateLimited);
        }
        Ok(failures)
    }

    fn record_auth_failure(&self, failures: &mut VecDeque<i64>) -> Result<(), AuthError> {
        let failed_at = now_unix();
        let connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
        connection.execute(
            "INSERT INTO local_login_failures(failed_at) VALUES(?1)",
            params![failed_at],
        )?;
        failures.push_back(failed_at);
        Ok(())
    }

    fn clear_auth_failures(&self, failures: &mut VecDeque<i64>) -> Result<(), AuthError> {
        let connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
        connection.execute("DELETE FROM local_login_failures", [])?;
        failures.clear();
        Ok(())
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

    /// Returns the one-time setup token for display by the local CLI only.
    pub fn bootstrap_token_for_terminal(&self) -> Result<Option<String>, AuthError> {
        self.bootstrap_token
            .lock()
            .map(|token| token.clone())
            .map_err(|_| AuthError::Unavailable)
    }

    /// Creates the first owner account only when the process-local bootstrap token matches.
    pub fn register_with_bootstrap_token(
        &self,
        supplied_token: &str,
        username: &str,
        display_name: &str,
        password: &str,
    ) -> Result<AuthCredentials, AuthError> {
        let mut token = self
            .bootstrap_token
            .lock()
            .map_err(|_| AuthError::Unavailable)?;
        let Some(expected_token) = token.as_deref() else {
            return Err(AuthError::InvalidBootstrapToken);
        };
        if !constant_time_eq(supplied_token.as_bytes(), expected_token.as_bytes()) {
            return Err(AuthError::InvalidBootstrapToken);
        }
        let credentials = self.register(username, display_name, password)?;
        *token = None;
        Ok(credentials)
    }

    pub(crate) fn register(
        &self,
        username: &str,
        display_name: &str,
        password: &str,
    ) -> Result<AuthCredentials, AuthError> {
        let (username, display_name) = validate_account_input(username, display_name, password)?;
        let display_name = display_name.as_str();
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

    pub fn login(
        &self,
        username: &str,
        password: &str,
        two_factor_code: Option<&str>,
    ) -> Result<AuthCredentials, AuthError> {
        let username = username.trim().to_ascii_lowercase();

        // Keep the rate-limit lock through verification so parallel requests
        // cannot all pass the threshold check before recording their failures.
        let mut failures = self.begin_auth_attempt()?;

        let account = {
            let connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
            connection.query_row(
                "SELECT username,display_name,salt,password_hash FROM local_account WHERE singleton=1",
                [],
                |row| Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,row.get::<_,Vec<u8>>(2)?,row.get::<_,Vec<u8>>(3)?)),
            ).optional()?
        }.ok_or(AuthError::NotConfigured)?;

        if password.is_empty() || password.len() > 1024 {
            self.record_auth_failure(&mut failures)?;
            return Err(AuthError::InvalidCredentials);
        }

        if account.0 != username {
            return self.login_member(&username, password, &mut failures);
        }

        let candidate = hash_password(password, &account.2);
        if !constant_time_eq(&candidate, &account.3) {
            self.record_auth_failure(&mut failures)?;
            return Err(AuthError::InvalidCredentials);
        }

        let encrypted_secret = {
            let connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
            connection
                .query_row(
                    "SELECT secret,salt FROM local_totp WHERE singleton=1 AND enabled=1",
                    [],
                    |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?)),
                )
                .optional()?
        };
        if let Some((encrypted_secret, totp_salt)) = encrypted_secret {
            let Some(code) = two_factor_code else {
                return Err(AuthError::TwoFactorRequired);
            };
            // Decryption derives a key with PBKDF2; never hold the SQLite
            // connection mutex while doing that CPU-intensive work.
            let secret = decrypt_totp_secret(&encrypted_secret, password, &totp_salt)?;
            let connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
            let current_secret = connection
                .query_row(
                    "SELECT secret,salt FROM local_totp WHERE singleton=1 AND enabled=1",
                    [],
                    |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?)),
                )
                .optional()?;
            if current_secret
                .as_ref()
                .is_none_or(|(stored_secret, stored_salt)| {
                    stored_secret != &encrypted_secret || stored_salt != &totp_salt
                })
            {
                drop(connection);
                self.record_auth_failure(&mut failures)?;
                return Err(AuthError::InvalidTwoFactor);
            }
            if !verify_two_factor_code(&connection, &secret, code)? {
                drop(connection);
                self.record_auth_failure(&mut failures)?;
                return Err(AuthError::InvalidTwoFactor);
            }
        }

        self.clear_auth_failures(&mut failures)?;
        drop(failures);
        self.create_session(account.0, account.1)
    }

    pub fn two_factor_enabled(&self) -> Result<bool, AuthError> {
        let connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
        connection
            .query_row(
                "SELECT enabled FROM local_totp WHERE singleton=1",
                [],
                |row| row.get::<_, bool>(0),
            )
            .optional()
            .map(|enabled| enabled.unwrap_or(false))
            .map_err(AuthError::from)
    }

    pub fn begin_two_factor_setup(&self, password: &str) -> Result<(String, String), AuthError> {
        let mut failures = self.begin_auth_attempt()?;
        let secret = totp::generate_secret().map_err(|_| AuthError::Random)?;
        let mut totp_salt = [0_u8; PASSWORD_SALT_BYTES];
        SystemRandom::new()
            .fill(&mut totp_salt)
            .map_err(|_| AuthError::Random)?;

        // Read the account snapshot under the connection lock, then perform
        // PBKDF2 and secret encryption without holding SQLite's mutex.
        let (username, account_salt, expected_hash, enabled) = {
            let connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
            let enabled: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM local_totp WHERE singleton=1 AND enabled=1)",
                [],
                |row| row.get(0),
            )?;
            let account = connection
                .query_row(
                    "SELECT username,salt,password_hash FROM local_account WHERE singleton=1",
                    [],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Vec<u8>>(1)?,
                            row.get::<_, Vec<u8>>(2)?,
                        ))
                    },
                )
                .optional()?
                .ok_or(AuthError::NotConfigured)?;
            (account.0, account.1, account.2, enabled)
        };
        if enabled {
            return Err(AuthError::TwoFactorAlreadyEnabled);
        }
        if password.is_empty()
            || password.len() > 1024
            || !constant_time_eq(&hash_password(password, &account_salt), &expected_hash)
        {
            self.record_auth_failure(&mut failures)?;
            return Err(AuthError::InvalidCredentials);
        }

        let encrypted_secret = encrypt_totp_secret(&secret, password, &totp_salt)?;
        let mut connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current_enabled: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM local_totp WHERE singleton=1 AND enabled=1)",
            [],
            |row| row.get(0),
        )?;
        if current_enabled {
            return Err(AuthError::TwoFactorAlreadyEnabled);
        }
        let current_hash: Vec<u8> = transaction
            .query_row(
                "SELECT password_hash FROM local_account WHERE singleton=1",
                [],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(AuthError::NotConfigured)?;
        if current_hash != expected_hash {
            return Err(AuthError::InvalidCredentials);
        }
        transaction.execute(
            "INSERT INTO local_totp(singleton,secret,salt,enabled,created_at)
             VALUES(1,?1,?2,0,?3)
             ON CONFLICT(singleton) DO UPDATE SET secret=excluded.secret,salt=excluded.salt,enabled=0,created_at=excluded.created_at",
            params![encrypted_secret.as_slice(), totp_salt.as_slice(), now_unix()],
        )?;
        transaction.execute("DELETE FROM local_recovery_codes", [])?;
        transaction.commit()?;
        connection.execute("DELETE FROM local_login_failures", [])?;
        failures.clear();
        drop(failures);
        Ok((
            totp::encode_secret(&secret),
            totp::provisioning_uri(&username, &secret),
        ))
    }

    pub fn confirm_two_factor_setup(
        &self,
        password: &str,
        code: &str,
    ) -> Result<Vec<String>, AuthError> {
        let mut failures = self.begin_auth_attempt()?;
        let (encrypted_secret, totp_salt, enabled, account_salt, expected_hash) = {
            let connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
            let (encrypted_secret, totp_salt, enabled): (Vec<u8>, Vec<u8>, bool) = connection
                .query_row(
                    "SELECT secret,salt,enabled FROM local_totp WHERE singleton=1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?
                .ok_or(AuthError::InvalidTwoFactor)?;
            let (account_salt, expected_hash): (Vec<u8>, Vec<u8>) = connection
                .query_row(
                    "SELECT salt,password_hash FROM local_account WHERE singleton=1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?
                .ok_or(AuthError::NotConfigured)?;
            (
                encrypted_secret,
                totp_salt,
                enabled,
                account_salt,
                expected_hash,
            )
        };
        if enabled {
            return Err(AuthError::TwoFactorAlreadyEnabled);
        }
        if password.is_empty()
            || password.len() > 1024
            || !constant_time_eq(&hash_password(password, &account_salt), &expected_hash)
        {
            self.record_auth_failure(&mut failures)?;
            return Err(AuthError::InvalidCredentials);
        }
        // PBKDF2-based decryption is deliberately outside the connection lock.
        let secret = decrypt_totp_secret(&encrypted_secret, password, &totp_salt)?;
        if !totp::verify(&secret, code, now_unix() as u64) {
            self.record_auth_failure(&mut failures)?;
            return Err(AuthError::InvalidTwoFactor);
        }

        let recovery_codes = (0..10)
            .map(|_| random_hex(16).map(|code| code.to_ascii_uppercase()))
            .collect::<Result<Vec<_>, _>>()?;
        let mut connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (current_secret, current_salt, current_enabled): (Vec<u8>, Vec<u8>, bool) = transaction
            .query_row(
                "SELECT secret,salt,enabled FROM local_totp WHERE singleton=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
            .ok_or(AuthError::InvalidTwoFactor)?;
        let current_hash: Vec<u8> = transaction
            .query_row(
                "SELECT password_hash FROM local_account WHERE singleton=1",
                [],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(AuthError::NotConfigured)?;
        if current_enabled {
            return Err(AuthError::TwoFactorAlreadyEnabled);
        }
        if current_secret != encrypted_secret
            || current_salt != totp_salt
            || current_hash != expected_hash
        {
            return Err(AuthError::InvalidTwoFactor);
        }

        for recovery_code in &recovery_codes {
            let normalized = recovery_code.to_ascii_lowercase();
            transaction.execute(
                "INSERT INTO local_recovery_codes(code_hash,created_at) VALUES(?1,?2)",
                params![digest(normalized.as_bytes()).as_slice(), now_unix()],
            )?;
        }
        transaction.execute("UPDATE local_totp SET enabled=1 WHERE singleton=1", [])?;
        transaction.commit()?;
        connection.execute("DELETE FROM local_login_failures", [])?;
        failures.clear();
        drop(failures);
        Ok(recovery_codes)
    }

    pub fn disable_two_factor(&self, password: &str, code: &str) -> Result<(), AuthError> {
        let mut failures = self.begin_auth_attempt()?;
        let (account_salt, expected_hash, encrypted_secret, totp_salt) = {
            let connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
            let (account_salt, expected_hash): (Vec<u8>, Vec<u8>) = connection
                .query_row(
                    "SELECT salt,password_hash FROM local_account WHERE singleton=1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?
                .ok_or(AuthError::NotConfigured)?;
            let (encrypted_secret, totp_salt): (Vec<u8>, Vec<u8>) = connection
                .query_row(
                    "SELECT secret,salt FROM local_totp WHERE singleton=1 AND enabled=1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?
                .ok_or(AuthError::InvalidTwoFactor)?;
            (account_salt, expected_hash, encrypted_secret, totp_salt)
        };
        if password.is_empty()
            || password.len() > 1024
            || !constant_time_eq(&hash_password(password, &account_salt), &expected_hash)
        {
            self.record_auth_failure(&mut failures)?;
            return Err(AuthError::InvalidCredentials);
        }
        let secret = decrypt_totp_secret(&encrypted_secret, password, &totp_salt)?;

        let mut connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current_hash: Vec<u8> = transaction
            .query_row(
                "SELECT password_hash FROM local_account WHERE singleton=1",
                [],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(AuthError::NotConfigured)?;
        let (current_secret, current_salt): (Vec<u8>, Vec<u8>) = transaction
            .query_row(
                "SELECT secret,salt FROM local_totp WHERE singleton=1 AND enabled=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .ok_or(AuthError::InvalidTwoFactor)?;
        if current_hash != expected_hash
            || current_secret != encrypted_secret
            || current_salt != totp_salt
        {
            return Err(AuthError::InvalidTwoFactor);
        }
        // TOTP verification is cheap; recovery-code consumption must remain
        // transactional so a code cannot be used twice.
        if !verify_two_factor_code(&transaction, &secret, code)? {
            drop(transaction);
            drop(connection);
            self.record_auth_failure(&mut failures)?;
            return Err(AuthError::InvalidTwoFactor);
        }
        transaction.execute("DELETE FROM local_totp", [])?;
        transaction.execute("DELETE FROM local_recovery_codes", [])?;
        transaction.execute("DELETE FROM local_sessions", [])?;
        transaction.commit()?;
        connection.execute("DELETE FROM local_login_failures", [])?;
        failures.clear();
        drop(failures);
        Ok(())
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
            "INSERT INTO local_sessions(token_hash,csrf_hash,expires_at,created_at,username) VALUES(?1,?2,?3,?4,?5)",
            params![token_hash.as_slice(), csrf_hash.as_slice(), expires_at, now_unix(), username],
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

    /// Resolves a valid session to its user and role.
    pub fn session_user(&self, token: &str) -> Option<(String, String, Role)> {
        if !self.validate(token, None) {
            return None;
        }
        let connection = self.connection.lock().ok()?;
        let session_username: Option<String> = connection
            .query_row(
                "SELECT username FROM local_sessions WHERE token_hash=?1",
                params![digest(token.as_bytes()).as_slice()],
                |row| row.get(0),
            )
            .ok()?;
        let owner: (String, String) = connection
            .query_row(
                "SELECT username,display_name FROM local_account WHERE singleton=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok()?;
        match session_username {
            None => Some((owner.0, owner.1, Role::Owner)),
            Some(name) if name == owner.0 => Some((owner.0, owner.1, Role::Owner)),
            Some(name) => {
                let (display_name, disabled): (String, bool) = connection
                    .query_row(
                        "SELECT display_name,disabled FROM local_users WHERE username=?1",
                        params![name],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .ok()?;
                (!disabled).then_some((name, display_name, Role::Member))
            }
        }
    }

    pub fn identity(&self, token: &str) -> Result<AuthIdentity, AuthError> {
        let (username, display_name, role) = self
            .session_user(token)
            .ok_or(AuthError::InvalidCredentials)?;
        Ok(AuthIdentity {
            username,
            display_name,
            role,
            csrf_token: csrf_for_token(token),
        })
    }

    pub fn actor_id(&self, token: &str) -> Option<String> {
        self.session_user(token)
            .map(|(username, _, role)| match role {
                Role::Owner => format!("operator:{username}"),
                Role::Member => format!("member:{username}"),
            })
    }

    fn login_member(
        &self,
        username: &str,
        password: &str,
        failures: &mut VecDeque<i64>,
    ) -> Result<AuthCredentials, AuthError> {
        let member = {
            let connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
            connection
                .query_row(
                    "SELECT display_name,salt,password_hash,disabled FROM local_users WHERE username=?1",
                    params![username],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Vec<u8>>(1)?,
                            row.get::<_, Vec<u8>>(2)?,
                            row.get::<_, bool>(3)?,
                        ))
                    },
                )
                .optional()?
        };
        // Always hash, even for unknown users, so timing does not reveal
        // which usernames exist.
        let (salt, expected) = member
            .as_ref()
            .map(|member| (member.1.clone(), member.2.clone()))
            .unwrap_or_else(|| (vec![0u8; PASSWORD_SALT_BYTES], vec![0u8; 32]));
        let candidate = hash_password(password, &salt);
        let valid = constant_time_eq(&candidate, &expected);
        match member {
            Some((display_name, _, _, false)) if valid => {
                self.clear_auth_failures(failures)?;
                self.create_session(username.to_owned(), display_name)
            }
            _ => {
                self.record_auth_failure(failures)?;
                Err(AuthError::InvalidCredentials)
            }
        }
    }

    /// Lists the owner followed by every member account.
    pub fn list_users(&self) -> Result<Vec<UserSummary>, AuthError> {
        let connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
        let mut users = Vec::new();
        if let Some(owner) = connection
            .query_row(
                "SELECT username,display_name,created_at FROM local_account WHERE singleton=1",
                [],
                |row| {
                    Ok(UserSummary {
                        username: row.get(0)?,
                        display_name: row.get(1)?,
                        role: Role::Owner,
                        disabled: false,
                        created_at: row.get(2)?,
                    })
                },
            )
            .optional()?
        {
            users.push(owner);
        }
        let mut statement = connection.prepare(
            "SELECT username,display_name,disabled,created_at FROM local_users ORDER BY username",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(UserSummary {
                username: row.get(0)?,
                display_name: row.get(1)?,
                role: Role::Member,
                disabled: row.get(2)?,
                created_at: row.get(3)?,
            })
        })?;
        for row in rows {
            users.push(row?);
        }
        Ok(users)
    }

    /// Creates a member account. Callers must have authorized the owner.
    pub fn create_member(
        &self,
        username: &str,
        display_name: &str,
        password: &str,
    ) -> Result<UserSummary, AuthError> {
        let (username, display_name) = validate_account_input(username, display_name, password)?;
        let mut salt = [0u8; PASSWORD_SALT_BYTES];
        SystemRandom::new()
            .fill(&mut salt)
            .map_err(|_| AuthError::Random)?;
        let password_hash = hash_password(password, &salt);
        let created_at = now_unix();
        let mut connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let owner_name: Option<String> = transaction
            .query_row(
                "SELECT username FROM local_account WHERE singleton=1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let Some(owner_name) = owner_name else {
            return Err(AuthError::NotConfigured);
        };
        let exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM local_users WHERE username=?1)",
            params![username],
            |row| row.get(0),
        )?;
        if exists || owner_name == username {
            return Err(AuthError::UserExists);
        }
        transaction.execute(
            "INSERT INTO local_users(username,display_name,salt,password_hash,disabled,created_at) VALUES(?1,?2,?3,?4,0,?5)",
            params![username, display_name, salt.as_slice(), password_hash.as_slice(), created_at],
        )?;
        transaction.commit()?;
        Ok(UserSummary {
            username,
            display_name,
            role: Role::Member,
            disabled: false,
            created_at,
        })
    }

    fn member_exists(connection: &Connection, username: &str) -> Result<bool, AuthError> {
        Ok(connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM local_users WHERE username=?1)",
            params![username.trim().to_ascii_lowercase()],
            |row| row.get(0),
        )?)
    }

    /// Deletes a member and revokes their sessions.
    pub fn delete_member(&self, username: &str) -> Result<(), AuthError> {
        let username = username.trim().to_ascii_lowercase();
        let mut connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !Self::member_exists(&transaction, &username)? {
            return Err(AuthError::UserNotFound);
        }
        transaction.execute(
            "DELETE FROM local_sessions WHERE username=?1",
            params![username],
        )?;
        transaction.execute(
            "DELETE FROM local_users WHERE username=?1",
            params![username],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Enables or disables a member. Disabling revokes their sessions.
    pub fn set_member_disabled(&self, username: &str, disabled: bool) -> Result<(), AuthError> {
        let username = username.trim().to_ascii_lowercase();
        let mut connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !Self::member_exists(&transaction, &username)? {
            return Err(AuthError::UserNotFound);
        }
        transaction.execute(
            "UPDATE local_users SET disabled=?2 WHERE username=?1",
            params![username, disabled],
        )?;
        if disabled {
            transaction.execute(
                "DELETE FROM local_sessions WHERE username=?1",
                params![username],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// Replaces a member's password and revokes their existing sessions.
    pub fn set_member_password(&self, username: &str, new_password: &str) -> Result<(), AuthError> {
        let username = username.trim().to_ascii_lowercase();
        if new_password.chars().count() < 12 || new_password.len() > 1024 {
            return Err(AuthError::InvalidInput);
        }
        let mut salt = [0u8; PASSWORD_SALT_BYTES];
        SystemRandom::new()
            .fill(&mut salt)
            .map_err(|_| AuthError::Random)?;
        let password_hash = hash_password(new_password, &salt);
        let mut connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = transaction.execute(
            "UPDATE local_users SET salt=?2,password_hash=?3 WHERE username=?1",
            params![username, salt.as_slice(), password_hash.as_slice()],
        )?;
        if changed == 0 {
            return Err(AuthError::UserNotFound);
        }
        transaction.execute(
            "DELETE FROM local_sessions WHERE username=?1",
            params![username],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Lets a member change their own password after proving the current one.
    /// The owner's password also protects the two-factor secret, so the owner
    /// account is excluded.
    pub fn change_own_password(
        &self,
        token: &str,
        current_password: &str,
        new_password: &str,
    ) -> Result<(), AuthError> {
        let (username, _, role) = self
            .session_user(token)
            .ok_or(AuthError::InvalidCredentials)?;
        if role != Role::Member {
            return Err(AuthError::NotAllowed);
        }
        let mut failures = self.begin_auth_attempt()?;
        let (salt, expected): (Vec<u8>, Vec<u8>) = {
            let connection = self.connection.lock().map_err(|_| AuthError::Unavailable)?;
            connection
                .query_row(
                    "SELECT salt,password_hash FROM local_users WHERE username=?1",
                    params![username],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?
                .ok_or(AuthError::UserNotFound)?
        };
        if current_password.is_empty()
            || current_password.len() > 1024
            || !constant_time_eq(&hash_password(current_password, &salt), &expected)
        {
            self.record_auth_failure(&mut failures)?;
            return Err(AuthError::InvalidCredentials);
        }
        self.clear_auth_failures(&mut failures)?;
        drop(failures);
        self.set_member_password(&username, new_password)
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

fn validate_account_input(
    username: &str,
    display_name: &str,
    password: &str,
) -> Result<(String, String), AuthError> {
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
    Ok((username, display_name.to_owned()))
}

fn encrypt_totp_secret(secret: &[u8], password: &str, salt: &[u8]) -> Result<Vec<u8>, AuthError> {
    let key_material = hash_password(password, salt);
    let unbound =
        aead::UnboundKey::new(&aead::AES_256_GCM, &key_material).map_err(|_| AuthError::Crypto)?;
    let key = aead::LessSafeKey::new(unbound);
    let mut nonce_bytes = [0_u8; 12];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .map_err(|_| AuthError::Random)?;
    let nonce = aead::Nonce::assume_unique_for_key(nonce_bytes);
    let mut ciphertext = secret.to_vec();
    key.seal_in_place_append_tag(nonce, aead::Aad::empty(), &mut ciphertext)
        .map_err(|_| AuthError::Crypto)?;
    let mut output = nonce_bytes.to_vec();
    output.extend_from_slice(&ciphertext);
    Ok(output)
}

fn decrypt_totp_secret(
    ciphertext: &[u8],
    password: &str,
    salt: &[u8],
) -> Result<Vec<u8>, AuthError> {
    if ciphertext.len() < 12 + 16 {
        return Err(AuthError::Crypto);
    }
    let nonce_bytes: [u8; 12] = ciphertext[..12].try_into().map_err(|_| AuthError::Crypto)?;
    let nonce = aead::Nonce::assume_unique_for_key(nonce_bytes);
    let key_material = hash_password(password, salt);
    let unbound =
        aead::UnboundKey::new(&aead::AES_256_GCM, &key_material).map_err(|_| AuthError::Crypto)?;
    let key = aead::LessSafeKey::new(unbound);
    let mut plaintext = ciphertext[12..].to_vec();
    let opened = key
        .open_in_place(nonce, aead::Aad::empty(), &mut plaintext)
        .map_err(|_| AuthError::Crypto)?;
    Ok(opened.to_vec())
}

fn verify_two_factor_code(
    connection: &Connection,
    secret: &[u8],
    supplied: &str,
) -> Result<bool, AuthError> {
    if totp::verify(secret, supplied, now_unix() as u64) {
        return Ok(true);
    }
    let normalized = supplied
        .chars()
        .filter(|character| *character != '-')
        .collect::<String>()
        .to_ascii_lowercase();
    if normalized.len() != 32 || !normalized.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Ok(false);
    }
    let changed = connection.execute(
        "DELETE FROM local_recovery_codes WHERE code_hash=?1",
        params![digest(normalized.as_bytes()).as_slice()],
    )?;
    Ok(changed == 1)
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
    fn first_owner_registration_requires_a_one_time_bootstrap_token() {
        let path =
            std::env::temp_dir().join(format!("qwark-auth-{}.sqlite3", random_hex(8).unwrap()));
        let auth = LocalAuth::open(&path).unwrap();
        let token = auth
            .bootstrap_token_for_terminal()
            .unwrap()
            .expect("fresh installation must have a setup token");
        assert_eq!(token.len(), TOKEN_BYTES * 2);
        assert!(matches!(
            auth.register_with_bootstrap_token(
                "incorrect-token",
                "owner",
                "Owner",
                "correct-horse-battery-staple"
            ),
            Err(AuthError::InvalidBootstrapToken)
        ));
        let credentials = auth
            .register_with_bootstrap_token(&token, "owner", "Owner", "correct-horse-battery-staple")
            .unwrap();
        assert!(auth.validate(&credentials.token, None));
        assert!(auth.bootstrap_token_for_terminal().unwrap().is_none());
        assert!(matches!(
            auth.register_with_bootstrap_token(
                &token,
                "another",
                "Another",
                "correct-horse-battery-staple"
            ),
            Err(AuthError::InvalidBootstrapToken)
        ));
        drop(auth);
        let reopened = LocalAuth::open(&path).unwrap();
        assert!(reopened.bootstrap_token_for_terminal().unwrap().is_none());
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
            auth.login("owner", "incorrect-password", None),
            Err(AuthError::InvalidCredentials)
        ));
        assert!(
            auth.login("owner", "correct-horse-battery-staple", None)
                .is_ok()
        );
        drop(auth);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = fs::remove_file(path.with_extension("sqlite3-shm"));
    }

    #[test]
    fn login_rate_limit_survives_process_restart() {
        let path =
            std::env::temp_dir().join(format!("qwark-auth-{}.sqlite3", random_hex(8).unwrap()));
        let auth = LocalAuth::open(&path).unwrap();
        auth.register("owner", "Owner", "correct-horse-battery-staple")
            .unwrap();
        for _ in 0..MAX_LOGIN_FAILURES {
            assert!(matches!(
                auth.login("owner", "wrong-password", None),
                Err(AuthError::InvalidCredentials)
            ));
        }
        drop(auth);

        let reopened = LocalAuth::open(&path).unwrap();
        assert!(matches!(
            reopened.login("owner", "correct-horse-battery-staple", None),
            Err(AuthError::RateLimited)
        ));
        drop(reopened);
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
                std::thread::spawn(move || auth.login("owner", "wrong-password", None))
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
            auth.login("owner", "correct-horse-battery-staple", None),
            Err(AuthError::RateLimited)
        ));

        drop(auth);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = fs::remove_file(path.with_extension("sqlite3-shm"));
    }

    #[test]
    fn optional_totp_requires_a_code_and_recovery_codes_are_single_use() {
        let path =
            std::env::temp_dir().join(format!("qwark-auth-{}.sqlite3", random_hex(8).unwrap()));
        let auth = LocalAuth::open(&path).unwrap();
        auth.register("owner", "Owner", "correct-horse-battery-staple")
            .unwrap();
        assert!(!auth.two_factor_enabled().unwrap());

        let (secret, uri) = auth
            .begin_two_factor_setup("correct-horse-battery-staple")
            .unwrap();
        assert!(uri.starts_with("otpauth://totp/Qwark:owner?"));
        let secret_bytes = decode_base32_for_test(&secret);
        let code = totp::code_at(&secret_bytes, now_unix() as u64 / 30);
        let stored_secret: Vec<u8> = auth
            .connection
            .lock()
            .unwrap()
            .query_row(
                "SELECT secret FROM local_totp WHERE singleton=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_ne!(
            stored_secret, secret_bytes,
            "the TOTP seed must be encrypted at rest"
        );
        let recovery_codes = auth
            .confirm_two_factor_setup("correct-horse-battery-staple", &code)
            .unwrap();
        assert_eq!(recovery_codes.len(), 10);
        assert!(auth.two_factor_enabled().unwrap());

        assert!(matches!(
            auth.login("owner", "correct-horse-battery-staple", None),
            Err(AuthError::TwoFactorRequired)
        ));
        let invalid_code = if code == "000000" { "000001" } else { "000000" };
        assert!(matches!(
            auth.login("owner", "correct-horse-battery-staple", Some(invalid_code)),
            Err(AuthError::InvalidTwoFactor)
        ));
        assert!(
            auth.login(
                "owner",
                "correct-horse-battery-staple",
                Some(&recovery_codes[0])
            )
            .is_ok()
        );
        assert!(matches!(
            auth.login(
                "owner",
                "correct-horse-battery-staple",
                Some(&recovery_codes[0])
            ),
            Err(AuthError::InvalidTwoFactor)
        ));

        drop(auth);
        let auth = LocalAuth::open(&path).unwrap();
        let current_code = totp::code_at(&secret_bytes, now_unix() as u64 / 30);
        assert!(
            auth.login("owner", "correct-horse-battery-staple", Some(&current_code))
                .is_ok()
        );
        auth.disable_two_factor("correct-horse-battery-staple", &current_code)
            .unwrap();
        assert!(!auth.two_factor_enabled().unwrap());

        drop(auth);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = fs::remove_file(path.with_extension("sqlite3-shm"));
    }

    fn decode_base32_for_test(encoded: &str) -> Vec<u8> {
        let mut output = Vec::new();
        let mut buffer = 0_u32;
        let mut bits = 0_u8;
        for byte in encoded.bytes() {
            let value = match byte {
                b'A'..=b'Z' => byte - b'A',
                b'2'..=b'7' => byte - b'2' + 26,
                _ => panic!("invalid base32"),
            };
            buffer = (buffer << 5) | u32::from(value);
            bits += 5;
            if bits >= 8 {
                bits -= 8;
                output.push((buffer >> bits) as u8);
                buffer &= (1_u32 << bits).wrapping_sub(1);
            }
        }
        output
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
        assert!(auth.validate(&credentials.token, Some(&first_identity.csrf_token)));
        assert!(auth.revoke(&credentials.token));
        assert!(!auth.validate(&credentials.token, None));

        drop(auth);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = fs::remove_file(path.with_extension("sqlite3-shm"));
    }

    #[test]
    fn members_are_created_by_the_owner_and_can_log_in() {
        let (auth, _guard) = test_auth("members-login");
        auth.register("owner", "Owner", "correct-horse-battery-staple")
            .unwrap();
        let member = auth
            .create_member("Alice", "Alice A.", "another-long-password")
            .unwrap();
        assert_eq!(member.username, "alice");
        assert_eq!(member.role, Role::Member);
        assert!(matches!(
            auth.create_member("alice", "Dup", "another-long-password"),
            Err(AuthError::UserExists)
        ));
        assert!(matches!(
            auth.create_member("owner", "Dup", "another-long-password"),
            Err(AuthError::UserExists)
        ));
        assert!(matches!(
            auth.create_member("bob", "Bob", "short"),
            Err(AuthError::InvalidInput)
        ));
        assert!(matches!(
            auth.login("alice", "wrong-password-here", None),
            Err(AuthError::InvalidCredentials)
        ));
        assert!(matches!(
            auth.login("ghost", "another-long-password", None),
            Err(AuthError::InvalidCredentials)
        ));
        let credentials = auth.login("alice", "another-long-password", None).unwrap();
        let identity = auth.identity(&credentials.token).unwrap();
        assert_eq!(identity.username, "alice");
        assert_eq!(identity.role, Role::Member);
        assert_eq!(
            auth.actor_id(&credentials.token).as_deref(),
            Some("member:alice")
        );
        let users = auth.list_users().unwrap();
        assert_eq!(users.len(), 2);
        assert_eq!(users[0].role, Role::Owner);
    }

    #[test]
    fn owner_sessions_keep_the_owner_role() {
        let (auth, _guard) = test_auth("owner-role");
        let owner = auth
            .register("owner", "Owner", "correct-horse-battery-staple")
            .unwrap();
        let identity = auth.identity(&owner.token).unwrap();
        assert_eq!(identity.role, Role::Owner);
        assert_eq!(
            auth.actor_id(&owner.token).as_deref(),
            Some("operator:owner")
        );
    }

    #[test]
    fn disabling_deleting_and_resetting_revoke_member_sessions() {
        let (auth, _guard) = test_auth("members-revoke");
        auth.register("owner", "Owner", "correct-horse-battery-staple")
            .unwrap();
        auth.create_member("alice", "Alice", "another-long-password")
            .unwrap();

        let session = auth.login("alice", "another-long-password", None).unwrap();
        auth.set_member_disabled("alice", true).unwrap();
        assert!(auth.session_user(&session.token).is_none());
        assert!(auth.login("alice", "another-long-password", None).is_err());
        auth.set_member_disabled("alice", false).unwrap();

        let session = auth.login("alice", "another-long-password", None).unwrap();
        auth.set_member_password("alice", "a-brand-new-password")
            .unwrap();
        assert!(auth.session_user(&session.token).is_none());
        assert!(auth.login("alice", "another-long-password", None).is_err());
        let session = auth.login("alice", "a-brand-new-password", None).unwrap();

        auth.delete_member("alice").unwrap();
        assert!(auth.session_user(&session.token).is_none());
        assert!(matches!(
            auth.delete_member("alice"),
            Err(AuthError::UserNotFound)
        ));
    }

    #[test]
    fn members_change_their_own_password_but_the_owner_cannot_use_that_path() {
        let (auth, _guard) = test_auth("members-password");
        let owner = auth
            .register("owner", "Owner", "correct-horse-battery-staple")
            .unwrap();
        auth.create_member("alice", "Alice", "another-long-password")
            .unwrap();
        let session = auth.login("alice", "another-long-password", None).unwrap();
        assert!(matches!(
            auth.change_own_password(&session.token, "not-the-password", "a-brand-new-password"),
            Err(AuthError::InvalidCredentials)
        ));
        auth.change_own_password(
            &session.token,
            "another-long-password",
            "a-brand-new-password",
        )
        .unwrap();
        assert!(auth.login("alice", "a-brand-new-password", None).is_ok());
        assert!(matches!(
            auth.change_own_password(
                &owner.token,
                "correct-horse-battery-staple",
                "a-brand-new-password"
            ),
            Err(AuthError::NotAllowed)
        ));
    }

    #[test]
    fn pre_multi_user_sessions_without_a_username_belong_to_the_owner() {
        let (auth, _guard) = test_auth("legacy-session");
        let owner = auth
            .register("owner", "Owner", "correct-horse-battery-staple")
            .unwrap();
        auth.connection
            .lock()
            .unwrap()
            .execute("UPDATE local_sessions SET username=NULL", [])
            .unwrap();
        let (name, _, role) = auth.session_user(&owner.token).unwrap();
        assert_eq!((name.as_str(), role), ("owner", Role::Owner));
    }

    struct TestAuthDir(std::path::PathBuf);
    impl Drop for TestAuthDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_auth(label: &str) -> (LocalAuth, TestAuthDir) {
        let dir = std::env::temp_dir().join(format!(
            "qwark-auth-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let auth = LocalAuth::open(&dir.join("auth.sqlite3")).unwrap();
        (auth, TestAuthDir(dir))
    }
}
