//! Credential primitive tests: encryption round-trip, nonce randomization,
//! AEAD tampering detection, Debug redaction, and DB CRUD.

use crate::common::{test_credential_key, test_pool};
use saturn::credentials::{decrypt, encrypt, CredentialKey, CryptoError};
use saturn::db;

#[test]
fn encryption_round_trips_under_a_fresh_nonce_each_time() {
    let key = test_credential_key();
    let plaintext = "sk-very-secret-bearer-token-12345";
    let first = encrypt(&key, plaintext);
    let second = encrypt(&key, plaintext);
    // Random nonce → different ciphertext for the same plaintext+key.
    assert_ne!(first, second);
    assert_eq!(decrypt(&key, &first).unwrap(), plaintext);
    assert_eq!(decrypt(&key, &second).unwrap(), plaintext);
}

#[test]
fn decrypt_rejects_tampering_a_wrong_key_and_a_short_blob() {
    let key = test_credential_key();
    let mut tampered = encrypt(&key, "secret");
    // Flip a bit in the ciphertext portion (after the 12-byte nonce).
    *tampered.last_mut().unwrap() ^= 0x01;
    let result = decrypt(&key, &tampered);
    assert!(matches!(result, Err(CryptoError::AuthFailed)));

    let other_key = CredentialKey::from_secret("a-completely-different-secret-string");
    let result = decrypt(&other_key, &encrypt(&key, "secret"));
    assert!(matches!(result, Err(CryptoError::AuthFailed)));

    // Anything shorter than the 12-byte nonce can't be a valid blob.
    let result = decrypt(&key, &[1, 2, 3]);
    assert!(matches!(result, Err(CryptoError::BlobTooShort(3))));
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
    let key = test_credential_key();

    let blob = encrypt(&key, "my-token-value");
    let created = db::create_credential(&pool, &user.id, "slack-token", blob.clone())
        .await
        .unwrap();
    assert_eq!(created.owner_user_id, user.id);
    assert_eq!(created.name, "slack-token");
    assert_eq!(created.encrypted_value, blob);

    let by_id = db::get_credential(&pool, &created.id).await.unwrap();
    assert_eq!(by_id.map(|c| c.id), Some(created.id.clone()));
    let by_name = db::get_credential_by_name(&pool, &user.id, "slack-token")
        .await
        .unwrap();
    assert_eq!(by_name.map(|c| c.id), Some(created.id.clone()));

    let listed = db::list_credentials_for_owner(&pool, &user.id)
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    // Decrypt confirms DB storage doesn't mangle the ciphertext bytes.
    let recovered = decrypt(&key, &listed[0].encrypted_value).unwrap();
    assert_eq!(recovered, "my-token-value");

    assert!(db::delete_credential(&pool, &created.id).await.unwrap());
    let after_delete = db::get_credential(&pool, &created.id).await.unwrap();
    assert!(after_delete.is_none());
    assert!(!db::delete_credential(&pool, &created.id).await.unwrap());
}

#[tokio::test]
async fn credential_unique_per_owner_and_name() {
    let pool = test_pool().await;
    let alice = db::create_or_get_user_by_name(&pool, "alice")
        .await
        .unwrap();
    let bob = db::create_or_get_user_by_name(&pool, "bob").await.unwrap();

    db::create_credential(&pool, &alice.id, "slack", vec![1, 2, 3])
        .await
        .unwrap();
    let dup = db::create_credential(&pool, &alice.id, "slack", vec![4, 5, 6]).await;
    assert!(
        dup.is_err(),
        "expected UNIQUE constraint violation on (owner, name)"
    );

    // Users have independent namespaces.
    db::create_credential(&pool, &bob.id, "slack", vec![7, 8, 9])
        .await
        .expect("different owner can reuse name");
}
