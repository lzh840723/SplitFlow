use std::collections::HashMap;
use std::sync::Mutex;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};
use splitflow_core::{SplitFlowError, SplitFlowResult};
use subtle::ConstantTimeEq;

/// Maximum entries per ephemeral store after lazy expiration eviction (`DD-2`).
pub const MAX_EPHEMERAL_ENTRIES: usize = 256;

/// TTL in seconds for `PendingConsentChallenge` (`DD-2`).
pub const CONSENT_TTL_SECS: u64 = 180;

/// TTL in seconds for `PendingUpstreamAuth` (`DD-2`).
pub const UPSTREAM_AUTH_TTL_SECS: u64 = 300;

/// TTL in seconds for `IssuedMcpAuthCode` (`DD-2`).
pub const MCP_CODE_TTL_SECS: u64 = 60;

/// Validate that `code_challenge_method` is strictly `"S256"`.
pub fn validate_code_challenge_method(method: &str) -> SplitFlowResult<()> {
    if method == "S256" {
        Ok(())
    } else {
        Err(SplitFlowError::Unauthorized(
            "unsupported code_challenge_method: only S256 is permitted".into(),
        ))
    }
}

/// Validate an incoming S256 `code_challenge` (43-character unpadded Base64URL string).
pub fn validate_code_challenge(challenge: &str) -> SplitFlowResult<()> {
    let bytes = challenge.as_bytes();
    let valid_chars = bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if bytes.len() == 43 && valid_chars {
        Ok(())
    } else {
        Err(SplitFlowError::Unauthorized(
            "invalid PKCE S256 code_challenge format".into(),
        ))
    }
}

/// Validate `code_verifier` against RFC 7636 Section 4.1 (`43..=128` unreserved ASCII chars).
pub fn validate_code_verifier(verifier: &str) -> SplitFlowResult<()> {
    let bytes = verifier.as_bytes();
    let valid_chars = bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'));
    if (43..=128).contains(&bytes.len()) && valid_chars {
        Ok(())
    } else {
        Err(SplitFlowError::Unauthorized(
            "invalid PKCE code_verifier format".into(),
        ))
    }
}

/// Verify PKCE `S256` `code_verifier` against `expected_challenge` in constant time.
pub fn verify_pkce_s256(code_verifier: &str, expected_challenge: &str) -> SplitFlowResult<()> {
    validate_code_verifier(code_verifier)?;
    validate_code_challenge(expected_challenge)?;

    let digest = Sha256::digest(code_verifier.as_bytes());
    let computed = URL_SAFE_NO_PAD.encode(digest);

    if computed.as_bytes().ct_eq(expected_challenge.as_bytes()).into() {
        Ok(())
    } else {
        Err(SplitFlowError::Unauthorized(
            "PKCE S256 verification failed".into(),
        ))
    }
}

/// Generate a cryptographically random 32-byte lowercase hexadecimal token (64 hex chars).
pub fn generate_random_hex_32() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Stage 1 ephemeral record: downstream consent challenge before redirecting to GitHub.
#[derive(Debug, Clone)]
pub struct PendingConsentChallenge {
    pub csrf_nonce: String,
    pub browser_session_id: String,
    pub client_id: String,
    pub client_redirect_uri: String,
    pub client_state: Option<String>,
    pub code_challenge: String,
    pub expires_at: u64,
}

/// Stage 2 ephemeral record: pending upstream GitHub OAuth callback state.
#[derive(Debug, Clone)]
pub struct PendingUpstreamAuth {
    pub browser_session_id: String,
    pub client_id: String,
    pub client_redirect_uri: String,
    pub client_state: Option<String>,
    pub code_challenge: String,
    pub expires_at: u64,
}

/// Stage 3 ephemeral record: one-time MCP authorization code ready for PKCE token exchange.
#[derive(Debug, Clone)]
pub struct IssuedMcpAuthCode {
    pub github_login: String,
    pub client_id: String,
    pub client_redirect_uri: String,
    pub code_challenge: String,
    pub expires_at: u64,
}

pub(crate) trait Expirable {
    fn expires_at(&self) -> u64;
}

impl Expirable for PendingConsentChallenge {
    fn expires_at(&self) -> u64 {
        self.expires_at
    }
}

impl Expirable for PendingUpstreamAuth {
    fn expires_at(&self) -> u64 {
        self.expires_at
    }
}

impl Expirable for IssuedMcpAuthCode {
    fn expires_at(&self) -> u64 {
        self.expires_at
    }
}

/// Bounded one-time ephemeral store with lazy expiration eviction and atomic take-on-consume.
#[derive(Debug)]
pub(crate) struct EphemeralStore<T> {
    inner: Mutex<HashMap<String, T>>,
    max_entries: usize,
}

impl<T: Expirable> EphemeralStore<T> {
    pub(crate) fn new(max_entries: usize) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            max_entries,
        }
    }

    pub(crate) fn insert(&self, key: String, value: T, now: u64) -> SplitFlowResult<()> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| SplitFlowError::Unauthorized("auth session store unavailable".into()))?;

        // Lazy eviction of expired items before checking capacity.
        guard.retain(|_, v| v.expires_at() > now);

        if guard.len() >= self.max_entries {
            return Err(SplitFlowError::Unauthorized(
                "auth session store capacity reached".into(),
            ));
        }

        guard.insert(key, value);
        Ok(())
    }

    /// Atomically remove `key` and verify it has not expired at `now` (`expires_at > now`).
    pub(crate) fn take(&self, key: &str, now: u64) -> SplitFlowResult<T> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| SplitFlowError::Unauthorized("auth session store unavailable".into()))?;

        let entry = guard
            .remove(key)
            .ok_or_else(|| SplitFlowError::Unauthorized("unknown or already consumed token".into()))?;

        if entry.expires_at() <= now {
            return Err(SplitFlowError::Unauthorized("ephemeral token expired".into()));
        }

        Ok(entry)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner.lock().map(|g| g.len()).unwrap_or(0)
    }
}
