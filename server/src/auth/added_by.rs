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
//! later (`details.maybe_added_through`), and, from the step-ups of any
//! authenticator of that tree: the recovery contact, the password, the TOTP
//! secret and the recovery codes set through them while they are still in
//! force, and the still-linked sign-in identities that may have been linked
//! through them (`details.maybe_identities_linked_through`). For a key
//! device the tree starts at every key of the same install (its earlier
//! lives).
//! Nothing is revoked because of this link.

use chrono::{DateTime, Utc};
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

/// One authenticator a removal names (`{type, id, label, created_at}`; the
/// label at the time of the removal; labels are chosen by whoever set it up,
/// so the creation time tells two equal labels apart).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct NamedAuthenticator {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: Uuid,
    pub label: String,
    pub created_at: DateTime<Utc>,
}

/// A factor (password, TOTP secret, recovery codes) set through an
/// authenticator of the tree and still the one in force:
/// `{set_at, by: {type, id}}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NamedFactor {
    pub set_at: DateTime<Utc>,
    pub by: SetBy,
}

/// The authenticator whose step-up set a factor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SetBy {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: Uuid,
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
    /// The current recovery contact, when a step-up of the tree set it.
    pub recovery_contact_set_through: Option<NamedContact>,
    /// The current password, when a step-up of the tree set it.
    pub password_set_through: Option<NamedFactor>,
    /// The current TOTP secret, when a step-up of the tree set it.
    pub totp_set_through: Option<NamedFactor>,
    /// The current recovery codes, when a step-up of the tree created them.
    pub recovery_codes_set_through: Option<NamedFactor>,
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
        for (key, factor) in [
            ("password_set_through", &self.password_set_through),
            ("totp_set_through", &self.totp_set_through),
            (
                "recovery_codes_set_through",
                &self.recovery_codes_set_through,
            ),
        ] {
            if let Some(f) = factor {
                map.insert(key.into(), json(f));
            }
        }
        if !self.maybe_identities_linked_through.is_empty() {
            map.insert(
                "maybe_identities_linked_through".into(),
                json(&self.maybe_identities_linked_through),
            );
        }
    }
}

/// Who reads a copy of another member's removal event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyReader {
    /// A system administrator: sees the member's authenticators (with
    /// labels and creation times), recovery contact and security log
    /// (factor changes with the authenticator of their step-up) through the
    /// admin routes, but not the member's linked sign-in identities.
    Admin,
    /// Anyone else (the recovery contact): none of these details.
    Other,
}

/// The detail fields a removal adds (`Named::add_to`).
const NAMED_KEYS: [&str; 7] = [
    "added_through",
    "maybe_added_through",
    "recovery_contact_set_through",
    "password_set_through",
    "totp_set_through",
    "recovery_codes_set_through",
    "maybe_identities_linked_through",
];

/// Strip from a copy what its reader could not see before: an
/// administrator's copy loses the linked identities, any other reader's copy
/// every named detail.
pub fn strip_for_copy(details: &mut Value, reader: CopyReader) {
    let Some(map) = details.as_object_mut() else {
        return;
    };
    match reader {
        CopyReader::Admin => {
            map.remove("maybe_identities_linked_through");
        }
        CopyReader::Other => {
            for key in NAMED_KEYS {
                map.remove(key);
            }
        }
    }
}

fn json<T: Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

/// How long after its step-up an identity link may complete: the OIDC flow
/// state lives [`crate::auth::login::OIDC_STATE_TTL_SECS`] from after the
/// step-up's commit and the provider exchange follows, so twice that.
const LINK_WINDOW_SECS: i64 = 2 * crate::auth::login::OIDC_STATE_TTL_SECS;

/// One node of the tree a removal walks.
#[derive(sqlx::FromRow)]
struct Node {
    kind: String,
    id: Uuid,
    label: String,
    state: String,
    created_at: DateTime<Utc>,
    start: bool,
}

/// What the removal of `a` (an authenticator of `user_id`) names. Reads
/// only; the caller holds the account lock.
///
/// The walk starts at `a` and, for a key device, at every row of the same
/// install of the account (its earlier keys, also revoked ones): a phone set
/// up again through one of the devices it had added would otherwise sit below
/// that device. Every detail uses this starting set and the tree below it.
#[tracing::instrument(skip(conn))]
pub async fn named_by_removal(
    conn: &mut PgConnection,
    user_id: Uuid,
    a: AuthenticatorRef,
) -> sqlx::Result<Named> {
    // UNION (not UNION ALL) keeps each row once, so wrong data with a cycle
    // cannot loop. Revoked rows are walked through but not named.
    let nodes: Vec<Node> = sqlx::query_as(
        "WITH RECURSIVE authenticators AS (
             SELECT 'key_device'::text AS kind, id, label, state, created_at,
                    added_by_type, added_by_id
               FROM approval_devices WHERE user_id = $1
             UNION ALL
             SELECT 'passkey'::text, id, label, state, created_at, added_by_type, added_by_id
               FROM passkeys WHERE user_id = $1
         ), start(kind, id) AS (
             SELECT $2::text, $3::uuid
             UNION
             SELECT 'key_device'::text, d.id
               FROM approval_devices d
              WHERE $2::text = 'key_device' AND d.user_id = $1
                AND d.device_id = (SELECT x.device_id FROM approval_devices x
                                    WHERE x.id = $3 AND x.user_id = $1)
         ), tree(kind, id) AS (
             SELECT kind, id FROM start
             UNION
             SELECT c.kind, c.id
               FROM tree t
               JOIN authenticators c ON c.added_by_type = t.kind AND c.added_by_id = t.id
         )
         SELECT c.kind, c.id, c.label, c.state, c.created_at,
                EXISTS (SELECT 1 FROM start s WHERE s.kind = c.kind AND s.id = c.id) AS start
           FROM tree t
           JOIN authenticators c ON c.kind = t.kind AND c.id = t.id
          ORDER BY c.created_at, c.id",
    )
    .bind(user_id)
    .bind(a.as_str())
    .bind(a.id)
    .fetch_all(&mut *conn)
    .await?;
    let added_through: Vec<NamedAuthenticator> = nodes
        .iter()
        .filter(|n| !n.start && n.state == "active")
        .map(|n| NamedAuthenticator {
            kind: n.kind.clone(),
            id: n.id,
            label: n.label.clone(),
            created_at: n.created_at,
        })
        .collect();
    let ids_of = |kind: &str| -> Vec<Uuid> {
        nodes
            .iter()
            .filter(|n| n.kind == kind)
            .map(|n| n.id)
            .collect()
    };
    let devices = ids_of("key_device");
    let passkeys = ids_of("passkey");
    let earliest = nodes.iter().filter(|n| n.start).map(|n| n.created_at).min();
    // Unknown origin, created at or after the earliest start: may have been
    // added through it.
    let maybe_added_through: Vec<NamedAuthenticator> = match earliest {
        None => Vec::new(),
        Some(earliest) => {
            sqlx::query_as(
                "WITH authenticators AS (
                     SELECT 'key_device'::text AS kind, id, label, state, created_at, added_by_type
                       FROM approval_devices WHERE user_id = $1
                     UNION ALL
                     SELECT 'passkey'::text, id, label, state, created_at, added_by_type
                       FROM passkeys WHERE user_id = $1
                 )
                 SELECT c.kind, c.id, c.label, c.created_at
                   FROM authenticators c
                  WHERE c.state = 'active' AND c.added_by_type IS NULL
                    AND NOT (c.kind = 'key_device' AND c.id = ANY($2))
                    AND NOT (c.kind = 'passkey' AND c.id = ANY($3))
                    AND c.created_at >= $4
                  ORDER BY c.created_at, c.id",
            )
            .bind(user_id)
            .bind(&devices)
            .bind(&passkeys)
            .bind(earliest)
            .fetch_all(&mut *conn)
            .await?
        }
    };
    // An event recorded with an authenticator of the tree.
    const BY_TREE: &str = "((e.authenticator_type = 'key_device' AND e.authenticator_id = ANY($2))
                          OR (e.authenticator_type = 'passkey' AND e.authenticator_id = ANY($3)))";
    // The step-up that set the current contact is recorded in the same
    // transaction as the contact, so its event time equals `named_at`.
    let recovery_contact_set_through: Option<NamedContact> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT c.id AS user_id, c.username
               FROM users u
               JOIN users c ON c.id = u.recovery_contact_id
              WHERE u.id = $1
                AND EXISTS (SELECT 1 FROM security_events e
                             WHERE e.subject_id = $1 AND e.event_type = 'step_up_action'
                               AND e.details->>'action' = 'recovery_contact.set'
                               AND {BY_TREE}
                               AND e.created_at = u.recovery_contact_named_at)"
        )))
        .bind(user_id)
        .bind(&devices)
        .bind(&passkeys)
        .fetch_optional(&mut *conn)
        .await?;
    // The factors: each change records its own event with the authenticator
    // whose step-up authorised it (same transaction). Named while that is
    // still the factor in force: the password or TOTP generation the event
    // made is the current one; the recovery codes of the current generation
    // were written in the event's transaction.
    let password_set_through = named_factor(
        conn,
        format!(
            "SELECT e.created_at, e.authenticator_type, e.authenticator_id
               FROM security_events e JOIN users u ON u.id = e.subject_id
              WHERE e.subject_id = $1 AND e.event_type IN ('password_set', 'password_changed')
                AND {BY_TREE}
                AND u.password_hash IS NOT NULL
                AND jsonb_typeof(e.details->'generation') = 'number'
                AND (e.details->>'generation') = u.password_generation::text
              ORDER BY e.created_at DESC, e.id DESC LIMIT 1"
        ),
        user_id,
        &devices,
        &passkeys,
    )
    .await?;
    let totp_set_through = named_factor(
        conn,
        format!(
            "SELECT e.created_at, e.authenticator_type, e.authenticator_id
               FROM security_events e JOIN users u ON u.id = e.subject_id
              WHERE e.subject_id = $1 AND e.event_type = 'authenticator_added'
                AND e.details->>'type' = 'totp'
                AND {BY_TREE}
                AND u.mfa_secret IS NOT NULL
                AND jsonb_typeof(e.details->'generation') = 'number'
                AND (e.details->>'generation') = u.totp_generation::text
              ORDER BY e.created_at DESC, e.id DESC LIMIT 1"
        ),
        user_id,
        &devices,
        &passkeys,
    )
    .await?;
    let recovery_codes_set_through = named_factor(
        conn,
        format!(
            "SELECT e.created_at, e.authenticator_type, e.authenticator_id
               FROM security_events e JOIN users u ON u.id = e.subject_id
              WHERE e.subject_id = $1 AND e.event_type = 'recovery_codes_created'
                AND {BY_TREE}
                AND EXISTS (SELECT 1 FROM recovery_codes rc
                             WHERE rc.user_id = $1 AND rc.generation = u.recovery_codes_generation
                               AND rc.created_at = e.created_at)
              ORDER BY e.created_at DESC, e.id DESC LIMIT 1"
        ),
        user_id,
        &devices,
        &passkeys,
    )
    .await?;
    // An identity link is a step-up (recorded with its provider) and, later,
    // the provider's callback, which records neither the step-up nor an
    // event. The step-up names the provider, and an account has at most one
    // identity per provider; that the link came from this step-up is only
    // inferred from the time. So the still-linked identity of a provider
    // linked within the flow's lifetime after an `identity.link` step-up for
    // that provider produced by an authenticator of the tree may have been
    // linked through it. Every such step-up counts (never the newest one
    // picked out of several).
    let maybe_identities_linked_through: Vec<NamedIdentity> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT i.id, i.provider_slug AS provider
               FROM user_identities i
              WHERE i.user_id = $1
                AND EXISTS (SELECT 1 FROM security_events e
                             WHERE e.subject_id = $1 AND e.event_type = 'step_up_action'
                               AND e.details->>'action' = 'identity.link'
                               AND {BY_TREE}
                               AND e.details->>'target_label' = i.provider_slug
                               AND e.created_at <= i.created_at
                               AND i.created_at < e.created_at + make_interval(secs => $4))
              ORDER BY i.created_at, i.id"
        )))
        .bind(user_id)
        .bind(&devices)
        .bind(&passkeys)
        .bind(LINK_WINDOW_SECS as f64)
        .fetch_all(&mut *conn)
        .await?;
    Ok(Named {
        added_through,
        maybe_added_through,
        recovery_contact_set_through,
        password_set_through,
        totp_set_through,
        recovery_codes_set_through,
        maybe_identities_linked_through,
    })
}

/// The newest matching factor event of `sql` (`$1` user, `$2`/`$3` the
/// tree's key devices and passkeys) as a [`NamedFactor`].
async fn named_factor(
    conn: &mut PgConnection,
    sql: String,
    user_id: Uuid,
    devices: &[Uuid],
    passkeys: &[Uuid],
) -> sqlx::Result<Option<NamedFactor>> {
    let row: Option<(DateTime<Utc>, String, Uuid)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(user_id)
        .bind(devices)
        .bind(passkeys)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(row.map(|(set_at, kind, id)| NamedFactor {
        set_at,
        by: SetBy { kind, id },
    }))
}
