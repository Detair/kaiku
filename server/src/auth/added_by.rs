//! "Added through": which of the account's own strong authenticators let a
//! key device or passkey in, and what a removal names because of it.
//!
//! Every key device and passkey records its parent when it is created
//! (`added_by_type`/`added_by_id`, migration `20261127000100_added_by.sql`):
//! the key device or passkey that issued and confirmed its `own` set-up, or
//! whose step-up let a passkey be added in a full session. Every other way in
//! (registration, an administrator, an account request, the command line)
//! records `none`. Rows from before this was recorded whose set-up row is
//! gone stay unknown (`NULL`).
//!
//! When an authenticator is removed or revoked, its notice names the
//! still-active authenticators added through it, the whole tree below it
//! (`details.added_through`), those whose origin is unknown and that came
//! later (`details.maybe_added_through`), the recovery contact set through
//! its step-up while it is still the contact, and the still-linked sign-in
//! identities that may have been linked through it
//! (`details.maybe_identities_linked_through`).
//! Nothing is revoked because of this link.

use serde::Serialize;
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::auth::strong::AuthenticatorRef;

/// Where a new key device or passkey came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddedBy {
    /// Another of the account's own strong authenticators let it in.
    Authenticator(AuthenticatorRef),
    /// It came in another way (registration, an administrator, an account
    /// request, the command line).
    Nothing,
}

impl AddedBy {
    /// The stored `(added_by_type, added_by_id)` pair.
    #[must_use]
    pub const fn columns(self) -> (&'static str, Option<Uuid>) {
        match self {
            Self::Authenticator(a) => (a.kind.as_str(), Some(a.id)),
            Self::Nothing => ("none", None),
        }
    }

    /// The parent of what a set-up creates: an `own` set-up names its issuer
    /// (the issuing key device, or the passkey whose step-up let a full PC
    /// session issue it); every other variant has none. `None` when an `own`
    /// set-up names no issuer (not a state the issuers write).
    #[must_use]
    pub fn of_enrollment(row: &crate::approvals::enrollments::EnrollmentRow) -> Option<Self> {
        use crate::approvals::enrollments::EnrollmentVariant;
        match EnrollmentVariant::parse(&row.variant)? {
            EnrollmentVariant::Own => match row.issuer_kind.as_str() {
                "key_device" => row
                    .issuer_device_id
                    .map(|id| Self::Authenticator(AuthenticatorRef::key_device(id))),
                "session" => row
                    .issuer_passkey_id
                    .map(|id| Self::Authenticator(AuthenticatorRef::passkey(id))),
                _ => None,
            },
            EnrollmentVariant::Admin
            | EnrollmentVariant::Request
            | EnrollmentVariant::Registration
            | EnrollmentVariant::Cli => Some(Self::Nothing),
        }
    }
}

/// One authenticator a removal names (`{type, id, label}`; the label at the
/// time of the removal).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct NamedAuthenticator {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: Uuid,
    pub label: String,
}

/// The recovery contact set through the removed authenticator's step-up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct NamedContact {
    pub user_id: Uuid,
    pub username: String,
}

/// A sign-in identity that may have been linked through the removed
/// authenticator's step-up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct NamedIdentity {
    pub id: Uuid,
    pub provider: String,
}

/// What a removal names. Every field is left out of the event's details
/// when it is empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Named {
    /// Still-active authenticators added through the removed one, directly
    /// or through others below it (also through ones already revoked).
    pub added_through: Vec<NamedAuthenticator>,
    /// Still-active authenticators whose origin is not known and that were
    /// created after the removed one: they may have been added through it.
    pub maybe_added_through: Vec<NamedAuthenticator>,
    /// The current recovery contact, when the removed one's step-up set it.
    pub recovery_contact_set_through: Option<NamedContact>,
    /// Still-linked sign-in identities that may have been linked through the
    /// removed one: linked within the flow's lifetime after an
    /// `identity.link` step-up for their provider that it produced (the link
    /// records no more).
    pub maybe_identities_linked_through: Vec<NamedIdentity>,
}

impl Named {
    /// Add the non-empty fields to an event's `details` object (additive).
    pub fn add_to(&self, details: &mut Value) {
        let Some(map) = details.as_object_mut() else {
            return;
        };
        if !self.added_through.is_empty() {
            map.insert("added_through".into(), json(&self.added_through));
        }
        if !self.maybe_added_through.is_empty() {
            map.insert(
                "maybe_added_through".into(),
                json(&self.maybe_added_through),
            );
        }
        if let Some(c) = &self.recovery_contact_set_through {
            map.insert("recovery_contact_set_through".into(), json(c));
        }
        if !self.maybe_identities_linked_through.is_empty() {
            map.insert(
                "maybe_identities_linked_through".into(),
                json(&self.maybe_identities_linked_through),
            );
        }
    }
}

fn json<T: Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

/// How long after its step-up an identity link can complete (the OIDC flow
/// state lives this long).
const LINK_WINDOW_SECS: i64 = crate::auth::login::OIDC_STATE_TTL_SECS;

/// What the removal of `a` (an authenticator of `user_id`) names. Reads
/// only; the caller holds the account lock.
#[tracing::instrument(skip(conn))]
pub async fn named_by_removal(
    conn: &mut PgConnection,
    user_id: Uuid,
    a: AuthenticatorRef,
) -> sqlx::Result<Named> {
    // The tree below `a`. UNION (not UNION ALL) keeps each row once, so wrong
    // data with a cycle cannot loop. Revoked rows are walked through but not
    // named.
    let added_through: Vec<NamedAuthenticator> = sqlx::query_as(
        "WITH RECURSIVE authenticators AS (
             SELECT 'key_device'::text AS kind, id, label, state, created_at,
                    added_by_type, added_by_id
               FROM approval_devices WHERE user_id = $1
             UNION ALL
             SELECT 'passkey'::text, id, label, state, created_at, added_by_type, added_by_id
               FROM passkeys WHERE user_id = $1
         ), tree(kind, id) AS (
             SELECT $2::text, $3::uuid
             UNION
             SELECT c.kind, c.id
               FROM tree t
               JOIN authenticators c ON c.added_by_type = t.kind AND c.added_by_id = t.id
         )
         SELECT c.kind, c.id, c.label
           FROM tree t
           JOIN authenticators c ON c.kind = t.kind AND c.id = t.id
          WHERE c.state = 'active' AND NOT (c.kind = $2 AND c.id = $3)
          ORDER BY c.created_at, c.id",
    )
    .bind(user_id)
    .bind(a.as_str())
    .bind(a.id)
    .fetch_all(&mut *conn)
    .await?;
    let maybe_added_through: Vec<NamedAuthenticator> = sqlx::query_as(
        "WITH authenticators AS (
             SELECT 'key_device'::text AS kind, id, label, state, created_at, added_by_type
               FROM approval_devices WHERE user_id = $1
             UNION ALL
             SELECT 'passkey'::text, id, label, state, created_at, added_by_type
               FROM passkeys WHERE user_id = $1
         )
         SELECT c.kind, c.id, c.label
           FROM authenticators c
          WHERE c.state = 'active' AND c.added_by_type IS NULL
            AND NOT (c.kind = $2 AND c.id = $3)
            AND c.created_at >= (SELECT x.created_at FROM authenticators x
                                  WHERE x.kind = $2 AND x.id = $3)
          ORDER BY c.created_at, c.id",
    )
    .bind(user_id)
    .bind(a.as_str())
    .bind(a.id)
    .fetch_all(&mut *conn)
    .await?;
    // The step-up that set the current contact is recorded in the same
    // transaction as the contact, so its event time equals `named_at`.
    let recovery_contact_set_through: Option<NamedContact> = sqlx::query_as(
        "SELECT c.id AS user_id, c.username
           FROM users u
           JOIN users c ON c.id = u.recovery_contact_id
          WHERE u.id = $1
            AND EXISTS (SELECT 1 FROM security_events e
                         WHERE e.subject_id = $1 AND e.event_type = 'step_up_action'
                           AND e.details->>'action' = 'recovery_contact.set'
                           AND e.authenticator_type = $2 AND e.authenticator_id = $3
                           AND e.created_at = u.recovery_contact_named_at)",
    )
    .bind(user_id)
    .bind(a.as_str())
    .bind(a.id)
    .fetch_optional(&mut *conn)
    .await?;
    // An identity link is a step-up (recorded with its provider) and, later,
    // the provider's callback, which records neither the step-up nor an
    // event. The step-up names the provider, and an account has at most one
    // identity per provider; that the link came from this step-up is only
    // inferred from the time. So the still-linked identity of a provider
    // linked within the flow's lifetime after an `identity.link` step-up for
    // that provider produced by `a` may have been linked through it. Every
    // such step-up counts (never the newest one picked out of several).
    let maybe_identities_linked_through: Vec<NamedIdentity> = sqlx::query_as(
        "SELECT i.id, i.provider_slug AS provider
           FROM user_identities i
          WHERE i.user_id = $1
            AND EXISTS (SELECT 1 FROM security_events e
                         WHERE e.subject_id = $1 AND e.event_type = 'step_up_action'
                           AND e.details->>'action' = 'identity.link'
                           AND e.authenticator_type = $2 AND e.authenticator_id = $3
                           AND e.details->>'target_label' = i.provider_slug
                           AND e.created_at <= i.created_at
                           AND i.created_at < e.created_at + make_interval(secs => $4))
          ORDER BY i.created_at, i.id",
    )
    .bind(user_id)
    .bind(a.as_str())
    .bind(a.id)
    .bind(LINK_WINDOW_SECS as f64)
    .fetch_all(&mut *conn)
    .await?;
    Ok(Named {
        added_through,
        maybe_added_through,
        recovery_contact_set_through,
        maybe_identities_linked_through,
    })
}
