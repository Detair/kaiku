//! Short-lived attachment links the server answers itself.
//!
//! `GET /api/messages/attachments/{id}/url` hands out a link that needs no
//! access token. Where the object storage has an address the viewer can reach
//! ([`Config::storage_is_public`]), that is a presigned storage URL. Everywhere
//! else (the bundled storage, only reachable inside the compose network) it is
//! a path of this server: `/api/messages/attachments/{id}/download` with the
//! variant, the expiry and a signature over the three. Both kinds behave the
//! same: whoever holds the link can load this one file until it expires.
//!
//! [`Config::storage_is_public`]: crate::config::Config::storage_is_public

use uuid::Uuid;

use crate::approvals::secrets::{b64u_decode, b64u_encode, ct_eq, keyed_hash, SecretPurpose};

/// Which stored object of an attachment is meant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Variant {
    Original,
    Thumbnail,
    Medium,
}

impl Variant {
    /// Parse the `variant` query parameter (absent: the original).
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Option<Self> {
        match raw {
            None => Some(Self::Original),
            Some("thumbnail") => Some(Self::Thumbnail),
            Some("medium") => Some(Self::Medium),
            Some(_) => None,
        }
    }

    /// The `variant` query parameter; `None` for the original.
    const fn query(self) -> Option<&'static str> {
        match self {
            Self::Original => None,
            Self::Thumbnail => Some("thumbnail"),
            Self::Medium => Some("medium"),
        }
    }

    /// The byte that stands for the variant in the signed input.
    const fn tag(self) -> u8 {
        match self {
            Self::Original => 0,
            Self::Thumbnail => 1,
            Self::Medium => 2,
        }
    }
}

/// The signature over attachment, variant and expiry (fixed-length fields).
fn signature(key: &[u8; 32], id: Uuid, variant: Variant, expires_at: i64) -> [u8; 32] {
    let mut input = Vec::with_capacity(16 + 1 + 8);
    input.extend_from_slice(id.as_bytes());
    input.push(variant.tag());
    input.extend_from_slice(&expires_at.to_be_bytes());
    keyed_hash(key, SecretPurpose::AttachmentLink, &input)
}

/// The link (a path on this server) that loads the file until `expires_at`
/// (Unix seconds).
#[must_use]
pub fn signed_path(key: &[u8; 32], id: Uuid, variant: Variant, expires_at: i64) -> String {
    let sig = b64u_encode(&signature(key, id, variant, expires_at));
    let variant = variant
        .query()
        .map(|v| format!("variant={v}&"))
        .unwrap_or_default();
    format!("/api/messages/attachments/{id}/download?{variant}exp={expires_at}&sig={sig}")
}

/// Whether `sig` is this server's signature for exactly this file and expiry,
/// and the link has not expired at `now` (Unix seconds).
#[must_use]
pub fn verify(
    key: &[u8; 32],
    id: Uuid,
    variant: Variant,
    expires_at: i64,
    sig: &str,
    now: i64,
) -> bool {
    let genuine = b64u_decode(sig)
        .is_some_and(|presented| ct_eq(&presented, &signature(key, id, variant, expires_at)));
    genuine && now < expires_at
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];
    const NOW: i64 = 1_800_000_000;

    fn sig_of(path: &str) -> &str {
        path.rsplit_once("sig=").expect("signature").1
    }

    #[test]
    fn a_link_is_good_for_its_file_variant_and_time_only() {
        let id = Uuid::from_u128(1);
        let exp = NOW + 300;
        let path = signed_path(&KEY, id, Variant::Thumbnail, exp);
        let sig = sig_of(&path);

        assert!(verify(&KEY, id, Variant::Thumbnail, exp, sig, NOW));
        assert!(verify(&KEY, id, Variant::Thumbnail, exp, sig, exp - 1));
        assert!(!verify(&KEY, id, Variant::Thumbnail, exp, sig, exp));
        assert!(!verify(&KEY, id, Variant::Thumbnail, exp + 1, sig, NOW));
        assert!(!verify(&KEY, id, Variant::Original, exp, sig, NOW));
        assert!(!verify(&KEY, id, Variant::Medium, exp, sig, NOW));
        let other = Uuid::from_u128(2);
        assert!(!verify(&KEY, other, Variant::Thumbnail, exp, sig, NOW));
        assert!(!verify(&[8; 32], id, Variant::Thumbnail, exp, sig, NOW));
        assert!(!verify(&KEY, id, Variant::Thumbnail, exp, "", NOW));
        assert!(!verify(&KEY, id, Variant::Thumbnail, exp, &sig[..42], NOW));
    }

    #[test]
    fn the_path_carries_the_variant_only_when_there_is_one() {
        let id = Uuid::from_u128(1);
        let base = format!("/api/messages/attachments/{id}/download?");
        let original = signed_path(&KEY, id, Variant::Original, NOW);
        assert!(original.starts_with(&format!("{base}exp={NOW}&sig=")));
        let medium = signed_path(&KEY, id, Variant::Medium, NOW);
        assert!(medium.starts_with(&format!("{base}variant=medium&exp={NOW}&sig=")));
        assert_eq!(sig_of(&medium).len(), 43);
    }

    #[test]
    fn variants_parse_like_the_query_parameter() {
        for v in [Variant::Original, Variant::Thumbnail, Variant::Medium] {
            assert_eq!(Variant::parse(v.query()), Some(v));
        }
        assert_eq!(Variant::parse(Some("large")), None);
        assert_eq!(Variant::parse(Some("")), None);
    }
}
