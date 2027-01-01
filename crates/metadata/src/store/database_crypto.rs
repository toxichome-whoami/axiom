use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use libsql::Connection;
use rand::{rngs::OsRng, RngCore};
use std::time::{SystemTime, UNIX_EPOCH};

const DB_URL_PREFIX: &str = "enc:v1:";
const DB_URL_KEY_NAME: &str = "database_url_encryption_key";

fn derive_key(secret: &str) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"axiom-database-url-v1:");
    hasher.update(secret.as_bytes());
    *hasher.finalize().as_bytes()
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

fn hex_decode(value: &str) -> Result<Vec<u8>, String> {
    if !value.len().is_multiple_of(2) {
        return Err("Invalid encrypted database URL encoding".to_string());
    }
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| "Invalid encrypted database URL encoding".to_string())?;
        let lo = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| "Invalid encrypted database URL encoding".to_string())?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

pub(super) fn is_encrypted_url(stored: &str) -> bool {
    stored.starts_with(DB_URL_PREFIX)
}

pub(super) fn encrypt_url(key: &[u8; 32], plaintext: &str) -> Result<String, String> {
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| format!("Unable to prepare database URL cipher: {e}"))?;
    let mut nonce_bytes = [0u8; 12];
    OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(nonce, plaintext.as_bytes())
        .map_err(|e| format!("Unable to encrypt database URL: {e}"))?;

    let mut combined = Vec::with_capacity(nonce_bytes.len() + ciphertext.len());
    combined.extend_from_slice(&nonce_bytes);
    combined.extend_from_slice(&ciphertext);
    Ok(format!("{}{}", DB_URL_PREFIX, hex_encode(&combined)))
}

pub(super) fn decrypt_url(key: &[u8; 32], stored: &str) -> Result<String, String> {
    // Legacy plaintext values are read as-is and migrated on startup.
    let Some(encoded) = stored.strip_prefix(DB_URL_PREFIX) else {
        return Ok(stored.to_string());
    };

    let combined = hex_decode(encoded)?;
    if combined.len() <= 12 {
        return Err("Encrypted database URL is truncated".to_string());
    }
    let (nonce_bytes, ciphertext) = combined.split_at(12);
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| format!("Unable to prepare database URL cipher: {e}"))?;
    let nonce = Nonce::from_slice(nonce_bytes);
    let plaintext = cipher
        .decrypt(nonce, ciphertext)
        .map_err(|e| format!("Unable to decrypt database URL: {e}"))?;
    String::from_utf8(plaintext)
        .map_err(|e| format!("Decrypted database URL is not valid UTF-8: {e}"))
}

/// Returns the per-store database URL encryption key, creating and persisting
/// it in `system_secrets` on first use.
pub(super) async fn get_or_create_key(conn: &Connection) -> Result<[u8; 32], String> {
    let mut rows = conn
        .query(
            "SELECT value FROM system_secrets WHERE key = ?1",
            [DB_URL_KEY_NAME],
        )
        .await
        .map_err(|e| format!("Failed to query database URL encryption key: {}", e))?;

    if let Ok(Some(row)) = rows.next().await {
        let secret: String = row
            .get(0)
            .map_err(|e| format!("Failed to read database URL encryption key: {}", e))?;
        return Ok(derive_key(&secret));
    }
    drop(rows);

    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let entropy = format!(
        "{}_{}_{}",
        uuid::Uuid::new_v4(),
        now_unix,
        uuid::Uuid::new_v4()
    );
    let secret = blake3::hash(entropy.as_bytes()).to_hex().to_string();

    conn.execute(
        "INSERT INTO system_secrets (key, value, created_at) VALUES (?1, ?2, ?3)",
        libsql::params![DB_URL_KEY_NAME, secret.as_str(), now_unix],
    )
    .await
    .map_err(|e| format!("Failed to persist database URL encryption key: {}", e))?;

    Ok(derive_key(&secret))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encrypt_decrypt_roundtrip() {
        let key = derive_key("test-secret");
        let plain = "postgres://user:password@localhost:5432/app";
        let encrypted = encrypt_url(&key, plain).unwrap();
        assert!(encrypted.starts_with(DB_URL_PREFIX));
        assert!(!encrypted.contains("postgres://"));
        assert_eq!(decrypt_url(&key, &encrypted).unwrap(), plain);
    }

    #[test]
    fn test_encrypt_uses_fresh_nonce() {
        let key = derive_key("test-secret");
        let first = encrypt_url(&key, "postgres://localhost/db").unwrap();
        let second = encrypt_url(&key, "postgres://localhost/db").unwrap();
        assert_ne!(first, second);
        assert_eq!(
            decrypt_url(&key, &first).unwrap(),
            decrypt_url(&key, &second).unwrap()
        );
    }

    #[test]
    fn test_decrypt_rejects_wrong_key_and_tampering() {
        let key = derive_key("test-secret");
        let other_key = derive_key("other-secret");
        let encrypted = encrypt_url(&key, "sqlite://data/app.db").unwrap();
        assert!(decrypt_url(&other_key, &encrypted).is_err());

        let mut tampered = encrypted.clone();
        let last = tampered.pop().unwrap();
        tampered.push(if last == '0' { '1' } else { '0' });
        assert!(decrypt_url(&key, &tampered).is_err());
        assert!(decrypt_url(&key, "enc:v1:00").is_err());
        assert!(decrypt_url(&key, "enc:v1:zz").is_err());
    }

    #[test]
    fn test_plaintext_legacy_value_passes_through() {
        let key = derive_key("test-secret");
        assert_eq!(
            decrypt_url(&key, "postgres://localhost/legacy").unwrap(),
            "postgres://localhost/legacy"
        );
    }

    #[tokio::test]
    async fn test_key_persists_across_lookups() {
        let db = libsql::Builder::new_local(":memory:")
            .build()
            .await
            .unwrap();
        let conn = db.connect().unwrap();
        crate::store::MetadataStore::create_tables(&conn)
            .await
            .unwrap();

        let first = get_or_create_key(&conn).await.unwrap();
        let second = get_or_create_key(&conn).await.unwrap();
        assert_eq!(first, second);

        let encrypted = encrypt_url(&first, "postgres://user:pass@db/app").unwrap();
        assert!(is_encrypted_url(&encrypted));
        assert_eq!(
            decrypt_url(&second, &encrypted).unwrap(),
            "postgres://user:pass@db/app"
        );
    }
}
