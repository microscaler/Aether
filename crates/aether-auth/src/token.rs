use hmac::{Hmac, KeyInit, Mac};
use parking_lot::Mutex;
use sha2::Sha256;
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

type HmacSha256 = Hmac<Sha256>;

const DEV_TOKEN_SECRET: &[u8] = b"aether-local-dev-token-secret-change-me";

/// Load the shared HMAC secret used by aggregators and nodes.
///
/// Production mTLS deployments must set `AETHER_TOKEN_SECRET_PATH` (preferred)
/// or `AETHER_TOKEN_SECRET`. The built-in value is available only when
/// `require_configured` is false for explicit local development.
pub fn load_runtime_token_secret(require_configured: bool) -> Result<Vec<u8>, String> {
    let mut secret = match std::env::var("AETHER_TOKEN_SECRET_PATH") {
        Ok(path) if !path.trim().is_empty() => std::fs::read(&path).map_err(|error| {
            format!("failed to read AETHER_TOKEN_SECRET_PATH at {path}: {error}")
        })?,
        _ => match std::env::var("AETHER_TOKEN_SECRET") {
            Ok(secret) if !secret.is_empty() => secret.into_bytes(),
            _ if require_configured => {
                return Err(
                    "AETHER_TOKEN_SECRET_PATH or AETHER_TOKEN_SECRET is required".to_string(),
                );
            }
            _ => DEV_TOKEN_SECRET.to_vec(),
        },
    };
    while secret
        .last()
        .is_some_and(|byte| matches!(byte, b'\n' | b'\r'))
    {
        secret.pop();
    }
    if secret.len() < 32 {
        return Err("Aether token secret must contain at least 32 bytes".to_string());
    }
    Ok(secret)
}

/// Manager responsible for generating, validating, and tracking token lifecycles to prevent replay attacks.
pub struct TokenManager {
    secret: Vec<u8>,
    // Store seen signatures and their associated timestamps to enforce single-use.
    seen_signatures: Mutex<HashMap<String, u64>>,
}

impl TokenManager {
    /// Creates a new TokenManager with the specified HMAC secret.
    pub fn new(secret: Vec<u8>) -> Self {
        Self {
            secret,
            seen_signatures: Mutex::new(HashMap::new()),
        }
    }

    /// Generates a signed token for a given node_id.
    /// Returns a string formatted as "node_id:timestamp:nonce:signature".
    pub fn generate_token(&self, node_id: &str) -> Result<String, String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| e.to_string())?;
        let now_secs = now.as_secs();
        let now_nanos = now.subsec_nanos();
        let payload = format!("{node_id}:{now_secs}:{now_nanos}");
        let mut mac = HmacSha256::new_from_slice(&self.secret).map_err(|e| e.to_string())?;
        mac.update(payload.as_bytes());
        let signature = hex::encode(mac.finalize().into_bytes());
        Ok(format!("{node_id}:{now_secs}:{now_nanos}:{signature}"))
    }

    /// Validates a token signature, verifies node ID, checks 60s expiration, and detects replay attacks.
    pub fn validate_token(&self, token: &str, expected_node_id: &str) -> Result<(), String> {
        let mut parts = token.split(':');
        let node_id = parts
            .next()
            .ok_or_else(|| "Malformed token format".to_string())?;
        let timestamp_str = parts
            .next()
            .ok_or_else(|| "Malformed token format".to_string())?;
        let nonce_str = parts
            .next()
            .ok_or_else(|| "Malformed token format".to_string())?;
        let signature = parts
            .next()
            .ok_or_else(|| "Malformed token format".to_string())?;
        if parts.next().is_some() {
            return Err("Malformed token format".to_string());
        }

        if node_id != expected_node_id {
            return Err("Token node_id mismatch".to_string());
        }

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_secs();
        let timestamp = timestamp_str.parse::<u64>().map_err(|e| e.to_string())?;

        // Expiration check: tokens expire after 60 seconds
        if now_secs < timestamp || now_secs > timestamp + 60 {
            return Err("Token expired or invalid timestamp".to_string());
        }

        // Validate signature
        let payload = format!("{node_id}:{timestamp_str}:{nonce_str}");
        let mut mac = HmacSha256::new_from_slice(&self.secret).map_err(|e| e.to_string())?;
        mac.update(payload.as_bytes());
        let expected_signature = hex::encode(mac.finalize().into_bytes());

        if signature != expected_signature {
            return Err("Invalid token signature".to_string());
        }

        // Lock map to check for replays and perform garbage collection
        let mut seen = self.seen_signatures.lock();
        if seen.contains_key(signature) {
            return Err("Replayed token detected".to_string());
        }

        // Insert new token signature
        seen.insert(signature.to_string(), timestamp);

        // Prune old entries to prevent memory leaks (older than 60s)
        let cutoff = now_secs.saturating_sub(60);
        seen.retain(|_, ts| *ts >= cutoff);

        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn test_token_lifecycle() {
        let secret = b"supersecretkeyforauthsupersecretkeyforauth".to_vec();
        let manager = TokenManager::new(secret);
        let node_id = "blade-01";

        // Generate token
        let token = manager.generate_token(node_id).unwrap();

        // Validate token
        assert!(manager.validate_token(&token, node_id).is_ok());

        // Replay validation must fail
        assert_eq!(
            manager.validate_token(&token, node_id).unwrap_err(),
            "Replayed token detected"
        );
    }

    #[test]
    fn test_token_mismatched_node() {
        let secret = b"supersecretkeyforauthsupersecretkeyforauth".to_vec();
        let manager = TokenManager::new(secret);
        let token = manager.generate_token("blade-01").unwrap();

        assert_eq!(
            manager.validate_token(&token, "blade-02").unwrap_err(),
            "Token node_id mismatch"
        );
    }

    #[test]
    fn test_token_expired() {
        let secret = b"supersecretkeyforauthsupersecretkeyforauth".to_vec();
        let manager = TokenManager::new(secret);
        let node_id = "blade-01";

        // Generate a token with a timestamp in the past (e.g. 100 seconds ago)
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let past_time = now - 100;
        let payload = format!("{node_id}:{past_time}:12345");

        let mut mac = HmacSha256::new_from_slice(&manager.secret).unwrap();
        mac.update(payload.as_bytes());
        let signature = hex::encode(mac.finalize().into_bytes());
        let expired_token = format!("{node_id}:{past_time}:12345:{signature}");

        assert_eq!(
            manager.validate_token(&expired_token, node_id).unwrap_err(),
            "Token expired or invalid timestamp"
        );
    }

    #[test]
    fn test_token_invalid_signature() {
        let secret = b"supersecretkeyforauthsupersecretkeyforauth".to_vec();
        let manager = TokenManager::new(secret);
        let node_id = "blade-01";
        let token = manager.generate_token(node_id).unwrap();
        let mut parts: Vec<&str> = token.split(':').collect();
        parts[3] = "invalid_signature_hex_code_123456";
        let tampered_token = format!("{}:{}:{}:{}", parts[0], parts[1], parts[2], parts[3]);

        assert!(manager.validate_token(&tampered_token, node_id).is_err());
    }

    #[test]
    fn test_token_malformed() {
        let secret = b"supersecretkeyforauthsupersecretkeyforauth".to_vec();
        let manager = TokenManager::new(secret);
        let node_id = "blade-01";

        assert_eq!(
            manager
                .validate_token("malformed_token", node_id)
                .unwrap_err(),
            "Malformed token format"
        );
        assert_eq!(
            manager
                .validate_token("part1:part2:part3", node_id)
                .unwrap_err(),
            "Malformed token format"
        );
    }

    #[test]
    fn test_token_non_numeric_timestamp() {
        let secret = b"supersecretkeyforauthsupersecretkeyforauth".to_vec();
        let manager = TokenManager::new(secret);
        let node_id = "blade-01";

        assert!(manager
            .validate_token("blade-01:not_a_number:12345:signature", node_id)
            .is_err());
    }

    #[test]
    fn test_token_future() {
        let secret = b"supersecretkeyforauthsupersecretkeyforauth".to_vec();
        let manager = TokenManager::new(secret);
        let node_id = "blade-01";

        // Generate a token with a timestamp in the future (e.g. +100 seconds)
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let future_time = now + 100;
        let payload = format!("{node_id}:{future_time}:12345");

        let mut mac = HmacSha256::new_from_slice(&manager.secret).unwrap();
        mac.update(payload.as_bytes());
        let signature = hex::encode(mac.finalize().into_bytes());
        let future_token = format!("{node_id}:{future_time}:12345:{signature}");

        assert_eq!(
            manager.validate_token(&future_token, node_id).unwrap_err(),
            "Token expired or invalid timestamp"
        );
    }
}
