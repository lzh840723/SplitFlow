use std::collections::BTreeSet;

use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use splitflow_core::{SplitFlowError, SplitFlowResult};

/// Scoped SplitFlow MCP Bearer JWT claims (`DD-4`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpJwtClaims {
    pub iss: String,
    pub sub: String,
    pub aud: String,
    pub iat: u64,
    pub exp: u64,
}

/// Sign an HS256 MCP Bearer JWT using the configured secret and injected timestamp.
pub fn issue_mcp_jwt(
    secret: &[u8],
    iss: &str,
    sub: &str,
    aud: &str,
    now_unix_secs: u64,
    ttl_secs: u64,
) -> SplitFlowResult<String> {
    let claims = McpJwtClaims {
        iss: iss.to_string(),
        sub: sub.trim().to_ascii_lowercase(),
        aud: aud.to_string(),
        iat: now_unix_secs,
        exp: now_unix_secs.saturating_add(ttl_secs),
    };

    jsonwebtoken::encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(secret),
    )
    .map_err(|_| SplitFlowError::Unauthorized("failed to sign MCP bearer token".into()))
}

/// Verify an HS256 MCP Bearer JWT fail-closed (`DD-4`):
/// - Rejects empty tokens or tokens containing whitespace.
/// - Pins `Algorithm::HS256` (blocks `alg: none` and asymmetric key confusion).
/// - Disables `jsonwebtoken` ambient `SystemTime::now()` expiration check (`validate_exp = false`)
///   and enforces `claims.exp <= now_unix_secs` exclusively against the injected clock (zero leeway).
/// - Requires `iss`, `sub`, `aud`, `exp` and exact issuer/audience matches.
/// - Re-checks normalized lowercase `sub` against the live `allowed_users` allowlist.
pub fn verify_mcp_jwt(
    token: &str,
    secret: &[u8],
    expected_iss: &str,
    expected_aud: &str,
    now_unix_secs: u64,
    allowed_users: &BTreeSet<String>,
) -> SplitFlowResult<String> {
    if token.is_empty() || token.chars().any(char::is_whitespace) {
        return Err(SplitFlowError::Unauthorized(
            "bearer token must be non-empty and contain no whitespace".into(),
        ));
    }

    let mut validation = Validation::new(Algorithm::HS256);
    validation.algorithms = vec![Algorithm::HS256];
    validation.validate_exp = false;
    validation.set_required_spec_claims(&["iss", "sub", "aud", "exp"]);
    validation.validate_aud = true;
    validation.set_audience(&[expected_aud]);
    validation.set_issuer(&[expected_iss]);

    let token_data = jsonwebtoken::decode::<McpJwtClaims>(
        token,
        &DecodingKey::from_secret(secret),
        &validation,
    )
    .map_err(|_| SplitFlowError::Unauthorized("invalid or forged bearer token".into()))?;

    if token_data.claims.exp <= now_unix_secs {
        return Err(SplitFlowError::Unauthorized("bearer token expired".into()));
    }

    let normalized_sub = token_data.claims.sub.trim().to_ascii_lowercase();
    if normalized_sub.is_empty() || !allowed_users.contains(&normalized_sub) {
        return Err(SplitFlowError::Unauthorized(format!(
            "token subject '{}' is not allowlisted",
            normalized_sub
        )));
    }

    Ok(normalized_sub)
}
