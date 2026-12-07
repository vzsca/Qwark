use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
    time::{Duration, Instant},
};

use serde::Serialize;
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

const SESSION_LIFETIME: Duration = Duration::from_secs(12 * 60 * 60);
const PAIRING_WINDOW: Duration = Duration::from_secs(60);
const MAX_PAIRING_FAILURES: usize = 5;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SessionError {
    #[error("pairing code is invalid or has already been used")]
    InvalidPairingCode,
    #[error("pairing is temporarily rate limited")]
    RateLimited,
    #[error("operator session is invalid or expired")]
    InvalidSession,
    #[error("operator session state is unavailable")]
    Unavailable,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct SessionCredentials {
    pub token: String,
    pub csrf_token: String,
    pub expires_in_seconds: u64,
}

struct Session {
    csrf_hash: [u8; 32],
    expires_at: Instant,
}

struct State {
    pairing_hash: [u8; 32],
    pairing_used: bool,
    pairing_failures: VecDeque<Instant>,
    sessions: HashMap<[u8; 32], Session>,
}

/// In-memory operator pairing and session authority.
///
/// The pairing code is shown once by the foreground Core process. Successful
/// pairing consumes it. Session bearer and CSRF tokens are stored only as
/// SHA-256 digests and expire automatically.
pub struct OperatorSessions {
    state: Mutex<State>,
}

impl OperatorSessions {
    pub fn new() -> (Self, String) {
        let pairing_code = Uuid::new_v4().simple().to_string();
        let pairing_hash = digest(&pairing_code);
        (
            Self {
                state: Mutex::new(State {
                    pairing_hash,
                    pairing_used: false,
                    pairing_failures: VecDeque::new(),
                    sessions: HashMap::new(),
                }),
            },
            pairing_code,
        )
    }

    pub fn create_session(&self, pairing_code: &str) -> Result<SessionCredentials, SessionError> {
        if pairing_code.is_empty() || pairing_code.len() > 64 {
            return Err(SessionError::InvalidPairingCode);
        }

        let mut state = self.state.lock().map_err(|_| SessionError::Unavailable)?;
        let now = Instant::now();

        while state
            .pairing_failures
            .front()
            .is_some_and(|attempt| now.duration_since(*attempt) >= PAIRING_WINDOW)
        {
            state.pairing_failures.pop_front();
        }
        if state.pairing_failures.len() >= MAX_PAIRING_FAILURES {
            return Err(SessionError::RateLimited);
        }

        let supplied_hash = digest(pairing_code);
        if state.pairing_used || !constant_time_eq(&supplied_hash, &state.pairing_hash) {
            state.pairing_failures.push_back(now);
            return Err(SessionError::InvalidPairingCode);
        }

        state.pairing_used = true;
        let token = Uuid::new_v4().simple().to_string() + &Uuid::new_v4().simple().to_string();
        let csrf_token = Uuid::new_v4().simple().to_string();
        state.sessions.insert(
            digest(&token),
            Session {
                csrf_hash: digest(&csrf_token),
                expires_at: now + SESSION_LIFETIME,
            },
        );

        Ok(SessionCredentials {
            token,
            csrf_token,
            expires_in_seconds: SESSION_LIFETIME.as_secs(),
        })
    }

    pub fn validate(&self, token: &str, csrf_token: Option<&str>) -> bool {
        if token.is_empty() || token.len() > 128 {
            return false;
        }
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        let token_hash = digest(token);
        let Some(session) = state.sessions.get(&token_hash) else {
            return false;
        };
        if Instant::now() >= session.expires_at {
            state.sessions.remove(&token_hash);
            return false;
        }
        match csrf_token {
            Some(value) => constant_time_eq(&digest(value), &session.csrf_hash),
            None => true,
        }
    }

    pub fn actor_id(&self, token: &str) -> Option<String> {
        if token.is_empty() || token.len() > 128 {
            return None;
        }
        let state = self.state.lock().ok()?;
        let token_hash = digest(token);
        let session = state.sessions.get(&token_hash)?;
        if Instant::now() >= session.expires_at {
            return None;
        }
        Some(format!(
            "operator:{}",
            token_hash[..8]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        ))
    }

    pub fn revoke(&self, token: &str) -> bool {
        if token.is_empty() || token.len() > 128 {
            return false;
        }
        self.state
            .lock()
            .map(|mut state| state.sessions.remove(&digest(token)).is_some())
            .unwrap_or(false)
    }
}

fn digest(value: &str) -> [u8; 32] {
    Sha256::digest(value.as_bytes()).into()
}

fn constant_time_eq(left: &[u8; 32], right: &[u8; 32]) -> bool {
    left.iter()
        .zip(right)
        .fold(0_u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_code_creates_one_session_and_is_consumed() {
        let (sessions, pairing_code) = OperatorSessions::new();
        let credentials = sessions.create_session(&pairing_code).unwrap();

        assert_eq!(credentials.expires_in_seconds, SESSION_LIFETIME.as_secs());
        assert!(sessions.validate(&credentials.token, None));
        assert!(sessions.validate(&credentials.token, Some(&credentials.csrf_token)));
        assert_eq!(
            sessions.create_session(&pairing_code),
            Err(SessionError::InvalidPairingCode)
        );
    }

    #[test]
    fn rejects_invalid_bearer_and_csrf_tokens() {
        let (sessions, pairing_code) = OperatorSessions::new();
        let credentials = sessions.create_session(&pairing_code).unwrap();

        assert!(!sessions.validate("not-a-session", None));
        assert!(!sessions.validate(&credentials.token, Some("wrong-csrf-token")));
        assert!(sessions.validate(&credentials.token, None));
    }

    #[test]
    fn revocation_invalidates_the_session() {
        let (sessions, pairing_code) = OperatorSessions::new();
        let credentials = sessions.create_session(&pairing_code).unwrap();

        assert!(sessions.revoke(&credentials.token));
        assert!(!sessions.validate(&credentials.token, None));
        assert!(!sessions.revoke(&credentials.token));
    }

    #[test]
    fn pairing_attempts_are_rate_limited() {
        let (sessions, _) = OperatorSessions::new();
        for _ in 0..MAX_PAIRING_FAILURES {
            assert_eq!(
                sessions.create_session("incorrect"),
                Err(SessionError::InvalidPairingCode)
            );
        }
        assert_eq!(
            sessions.create_session("incorrect"),
            Err(SessionError::RateLimited)
        );
    }
}
