//! Logins must survive library upgrades: tokens already handed out, saved
//! signing keys and stored password hashes have to stay valid.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use auth::config::AuthConfig;
use auth::state::{AuthState, AuthStore, KvStore};
use auth::token::{generate_paseto_token, verify_paseto_token, TokenKind};

#[derive(Default)]
struct MemoryStore(Mutex<BTreeMap<Vec<u8>, Vec<u8>>>);

impl KvStore for MemoryStore {
    fn kv_insert(&self, key: &[u8], value: &[u8]) -> Result<(), String> {
        self.0.lock().unwrap().insert(key.to_vec(), value.to_vec());
        Ok(())
    }
    fn kv_get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, String> {
        Ok(self.0.lock().unwrap().get(key).cloned())
    }
    fn kv_remove(&self, key: &[u8]) -> Result<(), String> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }
    fn kv_prefix(&self, prefix: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
        let entries = self.0.lock().unwrap();
        entries
            .iter()
            .filter(|(key, _)| key.starts_with(prefix))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }
}

fn state(keys: Arc<MemoryStore>, access_minutes: i64, refresh_days: i64) -> AuthState {
    let empty = || Arc::new(MemoryStore::default());
    let config = AuthConfig {
        access_token_ttl_minutes: access_minutes,
        refresh_token_ttl_days: refresh_days,
        ..Default::default()
    };
    let store = AuthStore::new(empty(), empty(), empty(), empty(), empty(), keys);
    AuthState::new(config, store).unwrap()
}

/// Created with rusty_paseto 0.7, ed25519-dalek 2 and argon2 0.5, for tests only.
/// The token is valid until 2126.
const OLD_KEY: &str = "0707070707070707070707070707070707070707070707070707070707070707\
                       ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c";
const OLD_TOKEN: &str = "v4.public.eyJleHAiOiIyMTI2LTEyLTA3VDEyOjU2OjIwKzAwOjAwIiwiaWF0IjoiMjAyNi0xMi0zMVQxMjo1NjoyMCswMDowMCIsIm5iZiI6IjIwMjYtMTItMzFUMTI6NTY6MjArMDA6MDAiLCJzdWIiOiJ1c2VyLTEiLCJ0b2tlbl91dWlkIjoiNDg1ZDEwMGEtYmY5Yi00NmQzLWJkODctMDUzYTEzZGUxMTViIn0WHU5g3KLE-nVwuG8xkAQCizwNQwyMgpvkFK_L7tIQOhx6jqtLtw6aZwNlHthk5IpVy8Od_vmWjqM2trDIS48L";
const OLD_TOKEN_UUID: &str = "485d100a-bf9b-46d3-bd87-053a13de115b";
const OLD_TOKEN_EXPIRY: i64 = 4952321780;
const OLD_PASSWORD_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHR2YWx1ZQ$3uE+e0PZWcKbBlWrO3FPKLTs4sHZVu6mCmyh5lCKMd4";

fn old_key() -> Vec<u8> {
    (0..OLD_KEY.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&OLD_KEY[i..i + 2], 16).unwrap())
        .collect()
}

fn old_keys() -> Arc<MemoryStore> {
    let keys = Arc::new(MemoryStore::default());
    keys.kv_insert(b"access_key", &old_key()).unwrap();
    keys.kv_insert(b"refresh_key", &old_key()).unwrap();
    keys
}

#[test]
fn old_tokens_and_keys_still_work() {
    let state = state(old_keys(), 15, 30);
    assert_eq!(state.access_key.to_vec(), old_key(), "a saved key must not be replaced");

    let details = verify_paseto_token(OLD_TOKEN, TokenKind::Refresh, &state).unwrap();
    assert_eq!(details.user_id, "user-1");
    assert_eq!(details.token_uuid.to_string(), OLD_TOKEN_UUID);
    assert_eq!(details.expires_in, OLD_TOKEN_EXPIRY);
}

#[test]
fn old_password_hashes_still_verify() {
    use argon2::{
        password_hash::{phc::PasswordHash, PasswordVerifier},
        Argon2,
    };
    let hash = PasswordHash::new(OLD_PASSWORD_HASH).unwrap();
    let check = |password: &[u8]| Argon2::default().verify_password(password, &hash).is_ok();
    assert!(check(b"correct horse"));
    assert!(!check(b"wrong horse"));
}

#[test]
fn new_tokens_round_trip_and_bad_ones_are_rejected() {
    let keys = Arc::new(MemoryStore::default());
    let first = state(keys.clone(), 15, 30);
    let token = generate_paseto_token("user-2", TokenKind::Access, &first).unwrap();

    // A restart loads the saved key, so the token stays valid.
    let restarted = state(keys, 15, 30);
    let details = verify_paseto_token(&token.token, TokenKind::Access, &restarted).unwrap();
    assert_eq!(details.user_id, "user-2");
    assert_eq!(details.token_uuid, token.token_uuid);

    // Access and refresh tokens use different keys.
    assert!(verify_paseto_token(&token.token, TokenKind::Refresh, &restarted).is_err());
    // Signed with someone else's key.
    assert!(verify_paseto_token(OLD_TOKEN, TokenKind::Refresh, &restarted).is_err());
    // Altered payload.
    let altered = OLD_TOKEN.replacen("eyJleHAi", "eyJleHBi", 1);
    assert!(verify_paseto_token(&altered, TokenKind::Refresh, &state(old_keys(), 15, 30)).is_err());
    // Expired.
    let expiring = state(Arc::new(MemoryStore::default()), -5, 30);
    let expired = generate_paseto_token("user-3", TokenKind::Access, &expiring).unwrap();
    assert!(verify_paseto_token(&expired.token, TokenKind::Access, &expiring).is_err());
}
