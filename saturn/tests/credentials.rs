//! Tests for the credentials primitive (Stream 1 of the integrations work).
//!
//! Covers encryption round-trip, nonce randomization, AEAD tampering detection,
//! Debug redaction, and the credentials CRUD ops at the DB layer. The REST
//! surface for credentials does not exist in Stream 1 — those tests land with
//! Stream 3 (the `/agents/{id}/integrations` endpoint family).

mod common;

use common::*;
use saturn::credentials::{decrypt, encrypt, CredentialKey, CryptoError};
use saturn::db;

const TEST_KEY_SECRET: &str = "test_key_test_key_test_key_test_key_test_key_test_key_test_key_!";

fn fresh_key() -> CredentialKey {
    CredentialKey::from_secret(TEST_KEY_SECRET)
}

#[test]
fn encrypt_decrypt_round_trip() {
    let key = fresh_key();
    let plaintext = "sk-very-secret-bearer-token-12345";
    let blob = encrypt(&key, plaintext);
    let recovered = decrypt(&key, &blob).expect("decrypt should succeed");
    assert_eq!(recovered, plaintext);
}

#[test]
fn encrypt_produces_different_ciphertext_for_same_plaintext() {
    let key = fresh_key();
    let plaintext = "same-input";
    let blob1 = encrypt(&key, plaintext);
    let blob2 = encrypt(&key, plaintext);
    // Random nonce → different ciphertext for the same plaintext+key.
    assert_ne!(blob1, blob2);
    // Both still decrypt to the same plaintext.
    assert_eq!(decrypt(&key, &blob1).unwrap(), plaintext);
    assert_eq!(decrypt(&key, &blob2).unwrap(), plaintext);
}

#[test]
fn decrypt_fails_on_tampered_ciphertext() {
    let key = fresh_key();
    let mut blob = encrypt(&key, "secret");
    // Flip a bit in the ciphertext portion (after the 12-byte nonce).
    let last = blob.len() - 1;
    blob[last] ^= 0x01;
    let result = decrypt(&key, &blob);
    assert!(matches!(result, Err(CryptoError::AuthFailed)));
}

#[test]
fn decrypt_fails_on_truncated_blob() {
    let key = fresh_key();
    // Anything shorter than the 12-byte nonce can't be a valid blob.
    let result = decrypt(&key, &[1, 2, 3]);
    assert!(matches!(result, Err(CryptoError::BlobTooShort(3))));
}

#[test]
fn decrypt_fails_with_wrong_key() {
    let blob = encrypt(&fresh_key(), "secret");
    let other_key = CredentialKey::from_secret("a-completely-different-secret-string");
    let result = decrypt(&other_key, &blob);
    assert!(matches!(result, Err(CryptoError::AuthFailed)));
}

#[test]
fn debug_redacts_encrypted_value() {
    let credential = db::Credential {
        id: "cred-id".to_string(),
        owner_user_id: "user-id".to_string(),
        name: "slack-token".to_string(),
        encrypted_value: vec![0xAA, 0xBB, 0xCC, 0xDD, 0xEE],
        created_at: 1000,
    };
    let formatted = format!("{:?}", credential);
    assert!(formatted.contains("[REDACTED 5 bytes]"));
    // Specifically: the ciphertext bytes must NOT appear in any form.
    assert!(!formatted.contains("AA"));
    assert!(!formatted.contains("0xAA"));
    assert!(!formatted.contains("170")); // 0xAA in decimal
}

#[tokio::test]
async fn credential_crud_round_trip() {
    let pool = test_pool().await;
    let user = db::create_or_get_user_by_name(&pool, "alice")
        .await
        .unwrap();
    let key = fresh_key();

    let blob = encrypt(&key, "my-token-value");
    let created = db::create_credential(&pool, &user.id, "slack-token", blob.clone())
        .await
        .unwrap();
    assert_eq!(created.owner_user_id, user.id);
    assert_eq!(created.name, "slack-token");
    assert_eq!(created.encrypted_value, blob);

    let by_id = db::get_credential(&pool, &created.id).await.unwrap();
    assert!(by_id.is_some());
    assert_eq!(by_id.unwrap().id, created.id);

    let by_name = db::get_credential_by_name(&pool, &user.id, "slack-token")
        .await
        .unwrap();
    assert_eq!(by_name.map(|c| c.id), Some(created.id.clone()));

    let listed = db::list_credentials_for_owner(&pool, &user.id)
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);

    // Round-trip the value through decrypt to confirm DB storage doesn't mangle bytes.
    let recovered = decrypt(&key, &listed[0].encrypted_value).unwrap();
    assert_eq!(recovered, "my-token-value");

    let deleted = db::delete_credential(&pool, &created.id).await.unwrap();
    assert!(deleted);
    let after_delete = db::get_credential(&pool, &created.id).await.unwrap();
    assert!(after_delete.is_none());
    let deleted_again = db::delete_credential(&pool, &created.id).await.unwrap();
    assert!(!deleted_again);
}

#[tokio::test]
async fn credential_unique_per_owner_and_name() {
    let pool = test_pool().await;
    let alice = db::create_or_get_user_by_name(&pool, "alice")
        .await
        .unwrap();
    let bob = db::create_or_get_user_by_name(&pool, "bob").await.unwrap();

    // Same name for the same owner → constraint violation on second insert.
    db::create_credential(&pool, &alice.id, "slack", vec![1, 2, 3])
        .await
        .unwrap();
    let dup = db::create_credential(&pool, &alice.id, "slack", vec![4, 5, 6]).await;
    assert!(
        dup.is_err(),
        "expected UNIQUE constraint violation on (owner, name)"
    );

    // Different owner + same name → fine; users have independent namespaces.
    db::create_credential(&pool, &bob.id, "slack", vec![7, 8, 9])
        .await
        .expect("different owner can reuse name");
}
