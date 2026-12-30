//! Data written to the database by older library versions must stay readable.
//!
//! The fixtures were written once with the real old crates (see the header of
//! `stored_data_v1.txt`) and must not be regenerated with newer ones.

use webauthn_rs::prelude::{Passkey, PasskeyAuthentication, PublicKeyCredential, Url};

use super::kdf::{self, Lane};

const FIXTURES: &str = include_str!("stored_data_v1.txt");

fn get(name: &str) -> &'static str {
    FIXTURES
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once(" = "))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v)
        .unwrap_or_else(|| panic!("missing fixture {name}"))
}

/// Passwords and bot tokens are stored in this one form; both ways a request
/// checks one, in buffers that earlier jobs used.
#[tokio::test]
async fn password_hash_from_argon2_0_5_verifies() {
    let hash = get("password_hash");
    let lane = Lane::Interactive;
    for _ in 0..2 {
        for (secret, right) in [("golden password 1", true), ("golden password 2", false)] {
            assert_eq!(kdf::verify(lane, secret, hash).await.unwrap(), right);
            let account = kdf::verify_account(lane, secret, Some(hash)).await;
            assert_eq!(account.unwrap(), right);
        }
        kdf::hash(lane, "another password").await.unwrap();
    }
}

#[tokio::test]
async fn new_password_hashes_keep_the_old_cost() {
    // `$argon2id$v=19$m=..,t=..,p=..$`: a changed default would also split the
    // login timing of old and new accounts.
    let head = |h: &str| h.split('$').take(4).collect::<Vec<_>>().join("$");
    let new = kdf::hash(Lane::Interactive, "x").await.unwrap();
    assert_eq!(head(&new), head(get("password_hash")));
}

#[test]
fn mfa_secret_from_aes_gcm_0_10_decrypts() {
    let secret = super::mfa_crypto::decrypt_mfa_secret(get("mfa_secret"), &[0x42; 32]).unwrap();
    assert_eq!(secret, "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP");
}

#[test]
fn passkey_from_webauthn_rs_0_5_5_signs_in() {
    let stored: Passkey = serde_json::from_str(get("passkey")).unwrap();
    let state: PasskeyAuthentication = serde_json::from_str(get("passkey_auth_state")).unwrap();
    let assertion: PublicKeyCredential = serde_json::from_str(get("passkey_assertion")).unwrap();
    let origin = Url::parse("https://chat.example.com").unwrap();
    let webauthn = webauthn_rs::WebauthnBuilder::new("chat.example.com", &origin)
        .unwrap()
        .build()
        .unwrap();
    let result = webauthn
        .finish_passkey_authentication(&assertion, &state)
        .unwrap();
    assert_eq!(result.cred_id(), stored.cred_id());

    // A rewrite (counter update) keeps the key.
    let again: Passkey = serde_json::from_str(&serde_json::to_string(&stored).unwrap()).unwrap();
    assert_eq!(again.cred_id(), stored.cred_id());
    assert_eq!(again.get_public_key(), stored.get_public_key());
}
