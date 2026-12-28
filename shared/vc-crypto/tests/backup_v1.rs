//! A key backup written with aes-gcm 0.10, argon2 0.5 and sha2 0.10 must stay
//! readable. The fixture was written once with those versions and must not be
//! regenerated with newer ones.

use vc_crypto::recovery::{EncryptedBackup, RecoveryKey};

const FIXTURE: &str = include_str!("fixtures/backup_v1.txt");

fn get(name: &str) -> &'static str {
    FIXTURE
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once(" = "))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v)
        .unwrap_or_else(|| panic!("missing fixture {name}"))
}

#[test]
fn backup_from_the_old_crypto_crates_opens() {
    let key = RecoveryKey::from_formatted_string(get("recovery_key")).unwrap();
    let backup: EncryptedBackup = serde_json::from_str(get("backup")).unwrap();
    assert_eq!(backup.decrypt(&key).unwrap(), b"golden backup");
    assert!(backup.decrypt(&RecoveryKey::generate()).is_err());
}
