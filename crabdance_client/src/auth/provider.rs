//! Authentication provider trait and types.

use async_trait::async_trait;
use std::sync::Arc;

use crate::auth::jwt::GenerateTokenError;

/// Authentication token with expiration information
#[derive(Debug, Clone)]
pub struct AuthToken {
    /// Raw token string (e.g., JWT token)
    pub token: String,
    /// Unix timestamp when the token expires
    pub expires_at: i64,
}

impl AuthToken {
    /// Create a new auth token
    pub fn new(token: String, expires_at: i64) -> Self {
        Self { token, expires_at }
    }

    /// Check if the token is expired or will expire within the buffer period
    pub fn is_expired(&self, buffer_seconds: i64) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        self.expires_at - buffer_seconds <= now
    }
}

/// Trait for authentication providers
///
/// Implementations can generate various types of authentication tokens
/// (JWT, OAuth, etc.) and manage token caching internally.
#[async_trait]
pub trait AuthProvider: Send + Sync {
    /// Get an authentication token (may be cached internally)
    ///
    /// Returns a token that can be used for authentication. The provider
    /// should handle caching and refresh internally.
    async fn get_token(&self) -> Result<AuthToken, GenerateTokenError>;
}

/// Type alias for boxed auth provider
pub type BoxedAuthProvider = Arc<dyn AuthProvider>;

#[cfg(test)]
mod tests {
    use super::*;

    /// Current unix time in seconds, matching `is_expired`'s internal clock.
    fn now_secs() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    #[test]
    fn test_is_expired_not_yet_expired_returns_false() {
        // Expires well beyond now + buffer: not expired.
        let token = AuthToken::new("t".to_string(), now_secs() + 1_000);
        assert!(!token.is_expired(60));
    }

    #[test]
    fn test_is_expired_exactly_at_buffer_boundary_returns_true() {
        // expires_at - buffer == now, so the `<=` boundary counts as expired.
        // Using now + buffer keeps this robust even if the wall clock advances
        // a tick between capture and the check (now' >= now only strengthens
        // the `<=`).
        let buffer = 60;
        let token = AuthToken::new("t".to_string(), now_secs() + buffer);
        assert!(token.is_expired(buffer));
    }

    #[test]
    fn test_is_expired_past_expiry_returns_true() {
        // Already expired even with a zero buffer.
        let token = AuthToken::new("t".to_string(), now_secs() - 100);
        assert!(token.is_expired(0));
    }
}
