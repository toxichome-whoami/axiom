use std::time::{SystemTime, UNIX_EPOCH};

pub const TRUSTED_DEVICE_TTL_SECS: i64 = 30 * 24 * 60 * 60; // 30 days trusted device token
pub const MAX_ACCOUNT_FAILED_ATTEMPTS: u32 = 5;
pub const MAX_TRUSTED_ACCOUNT_FAILED_ATTEMPTS: u32 = 15;
pub const ACCOUNT_LOCKOUT_WINDOW_SECS: u64 = 15 * 60; // 15 minutes lockout window
pub const SETUP_SESSION_TTL_SECS: i64 = 30 * 24 * 60 * 60; // 30 days initial admin setup session
pub const LOGIN_SESSION_TTL_SECS: i64 = 7 * 24 * 60 * 60; // 7 days standard admin login session

/// Helper to generate and verify HMAC-signed trusted device tokens
pub(super) fn verify_trusted_device_token(cookie_val: &str, username: &str, secret: &str) -> bool {
    let parts: Vec<&str> = cookie_val.split('.').collect();
    if parts.len() != 3 {
        return false;
    }
    let (u, exp_str, sig) = (parts[0], parts[1], parts[2]);
    if u != username {
        return false;
    }
    let exp: i64 = match exp_str.parse() {
        Ok(v) => v,
        Err(_) => return false,
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    if exp < now {
        return false;
    }
    let msg = format!("{}.{}.{}", u, exp, secret);
    let expected_sig = blake3::hash(msg.as_bytes()).to_hex().to_string();
    axiom_cluster::signing::constant_time_str_eq(sig, &expected_sig)
}

pub(super) fn create_trusted_device_token(username: &str, secret: &str) -> (String, i64) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let exp = now + TRUSTED_DEVICE_TTL_SECS;
    let msg = format!("{}.{}.{}", username, exp, secret);
    let sig = blake3::hash(msg.as_bytes()).to_hex().to_string();
    (format!("{}.{}.{}", username, exp, sig), exp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_trusted_device_token_lifecycle() {
        let username = "admin_sec_test";
        let secret = "axiom_secret_test_entropy_9988";
        let (token, exp) = create_trusted_device_token(username, secret);

        assert!(exp > 0);
        assert!(verify_trusted_device_token(&token, username, secret));

        // Tampered username fails
        assert!(!verify_trusted_device_token(&token, "attacker", secret));

        // Tampered secret fails
        assert!(!verify_trusted_device_token(
            &token,
            username,
            "wrong_secret"
        ));

        // Malformed token fails
        assert!(!verify_trusted_device_token(
            "garbage.token",
            username,
            secret
        ));
    }

    #[test]
    fn test_lockout_constants() {
        assert_eq!(MAX_ACCOUNT_FAILED_ATTEMPTS, 5);
        assert_eq!(MAX_TRUSTED_ACCOUNT_FAILED_ATTEMPTS, 15);
        assert_eq!(ACCOUNT_LOCKOUT_WINDOW_SECS, 900);
    }
}
