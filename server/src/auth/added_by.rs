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
//! device the tree starts at the removed key and the keys it replaced
//! (`replaces_id`, its earlier lives). The notice also names what the
//! removed one itself was added through (`details.removed_was_added_through`).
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
    /// Its direct parent, when that is not the removed authenticator itself
    /// (an earlier key the removed one replaced, or one in between).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[sqlx(skip)]
    pub through: Option<Through>,
}

/// The direct parent of a named entry: `{type, id, label}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Through {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: Uuid,
    pub label: String,
}

/// An earlier key the removed key device replaced (the same install set up
/// again): `{id, label, created_at, revoked_at}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReplacedKey {
    pub id: Uuid,
    pub label: String,
    pub created_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
}

/// A factor (password, TOTP secret, recovery codes) set through an
/// authenticator of the tree and still the one in force:
/// `{set_at, by: {type, id}}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NamedFactor {
    pub set_at: DateTime<Utc>,
    pub by: SetBy,
}

/// The authenticator whose step-up set a factor, the contact, or linked an
/// identity: `{type, id, label}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SetBy {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: Uuid,
    pub label: String,
}

/// The authenticator the removed one was added through:
/// `{type, id, label, created_at, active}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct NamedParent {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: Uuid,
    pub label: String,
    pub created_at: DateTime<Utc>,
    pub active: bool,
}

/// The recovery contact set through the removed authenticator's step-up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NamedContact {
    pub user_id: Uuid,
    pub username: String,
    /// The authenticator whose step-up set it.
    pub by: SetBy,
}

/// A sign-in identity that may have been linked through the removed
/// authenticator's step-up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NamedIdentity {
    pub id: Uuid,
    pub provider: String,
    /// The authenticator whose link step-up the match rests on (the newest
    /// one when several of the tree match).
    pub by: SetBy,
}

/// What a removal names. Every field is left out of the event's details
/// when it is empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Named {
    /// Still-active authenticators added through the removed one, directly
    /// or through others below it (also through ones already revoked).
    pub added_through: Vec<NamedAuthenticator>,
    /// The earlier keys the removed key device replaced: what was added or
    /// set through them is named too.
    pub replaced_keys: Vec<ReplacedKey>,
    /// Still-active authenticators whose origin is not known and that were
    /// created after the removed one: they may have been added through it.
    pub maybe_added_through: Vec<NamedAuthenticator>,
    /// The authenticator the removed one itself was added through (when
    /// recorded), still active or not.
    pub removed_was_added_through: Option<NamedParent>,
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
        if !self.replaced_keys.is_empty() {
            map.insert("replaced_keys".into(), json(&self.replaced_keys));
        }
        if !self.added_through.is_empty() {
            map.insert("added_through".into(), json(&self.added_through));
        }
        if !self.maybe_added_through.is_empty() {
            map.insert(
                "maybe_added_through".into(),
                json(&self.maybe_added_through),
            );
        }
        if let Some(p) = &self.removed_was_added_through {
            map.insert("removed_was_added_through".into(), json(p));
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

/// Who reads another member's removal event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyReader {
    /// A system administrator in the elevated admin log: sees the member's
    /// authenticators, recovery contact and security log (factor changes
    /// with the authenticator of their step-up) there, but no route shows
    /// the member's linked sign-in identities.
    ElevatedAdmin,
    /// A copy of the notice (the recovery contact, and administrators, who
    /// read it without elevation): none of these details. Without elevation
    /// an administrator sees a member's active authenticators and contact,
    /// but not where they came from, which step-up set a factor or the
    /// contact, or when.
    Copy,
}

/// The detail fields a removal adds (`Named::add_to`).
const NAMED_KEYS: [&str; 9] = [
    "added_through",
    "replaced_keys",
    "maybe_added_through",
    "removed_was_added_through",
    "recovery_contact_set_through",
    "password_set_through",
    "totp_set_through",
    "recovery_codes_set_through",
    "maybe_identities_linked_through",
];

/// Strip what its reader could not see before: the elevated admin log loses
/// the linked identities, a notice copy every named detail.
pub fn strip_for_copy(details: &mut Value, reader: CopyReader) {
    let Some(map) = details.as_object_mut() else {
        return;
    };
    match reader {
        CopyReader::ElevatedAdmin => {
            map.remove("maybe_identities_linked_through");
        }
        CopyReader::Copy => {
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
    revoked_at: Option<DateTime<Utc>>,
    start: bool,
    parent_type: Option<String>,
    parent_id: Option<Uuid>,
    parent_label: Option<String>,
}

/// What the removal of `a` (an authenticator of `user_id`) names. Reads
/// only; the caller holds the account lock.
///
/// The walk starts at `a` and, for a key device, at the keys it replaced
/// (`replaces_id`, followed back transitively: the same phone set up again,
/// recorded by the server when it revoked the old key in that set-up's
/// transaction). A phone set up again through one of the devices it had
/// added would otherwise sit below that device. Which live key a set-up
/// replaces follows the install id the claiming phone sends; the server
/// records the result, and the removal lists it (`replaced_keys`, and
/// `through` on each entry). An install id alone (its key already removed)
/// links nothing. Every detail uses this starting set and the tree below it.
#[tracing::instrument(skip(conn))]
pub async fn named_by_removal(
    conn: &mut PgConnection,
    user_id: Uuid,
    a: AuthenticatorRef,
) -> sqlx::Result<Named> {
    // UNION (not UNION ALL) keeps each row once, so wrong data with a cycle
    // cannot loop. Revoked rows are walked through but not named. Each
    // level reads its children through the parent-edge indexes, and each
    // node's row and parent are read by primary key (only the account's own
    // rows): the cost grows with the size of the tree, never with its depth
    // times the account's rows, whatever the planner's row estimates.
    let nodes: Vec<Node> = sqlx::query_as(
        "WITH RECURSIVE start(kind, id) AS (
             SELECT $2::text, $3::uuid
             UNION
             SELECT 'key_device'::text, r.id
               FROM start s
               JOIN approval_devices d ON s.kind = 'key_device' AND d.id = s.id
                                      AND d.user_id = $1
               JOIN approval_devices r ON r.id = d.replaces_id AND r.user_id = $1
         ), tree(kind, id) AS (
             SELECT kind, id FROM start
             UNION
             SELECT c.kind, c.id
               FROM tree t
               CROSS JOIN LATERAL (
                   SELECT 'key_device'::text AS kind, d.id
                     FROM approval_devices d
                    WHERE d.user_id = $1 AND d.added_by_id = t.id AND d.added_by_type = t.kind
                   UNION ALL
                   SELECT 'passkey'::text, p.id
                     FROM passkeys p
                    WHERE p.user_id = $1 AND p.added_by_id = t.id AND p.added_by_type = t.kind
               ) c
         )
         SELECT c.kind, c.id, c.label, c.state, c.created_at, c.revoked_at,
                EXISTS (SELECT 1 FROM start s WHERE s.kind = c.kind AND s.id = c.id) AS start,
                p.kind AS parent_type, p.id AS parent_id, p.label AS parent_label
           FROM tree t
           CROSS JOIN LATERAL (
               SELECT 'key_device'::text AS kind, d.id, d.label, d.state, d.created_at,
                      d.revoked_at, d.added_by_type, d.added_by_id
                 FROM approval_devices d
                WHERE t.kind = 'key_device' AND d.id = t.id AND d.user_id = $1
               UNION ALL
               SELECT 'passkey'::text, k.id, k.label, k.state, k.created_at,
                      k.revoked_at, k.added_by_type, k.added_by_id
                 FROM passkeys k
                WHERE t.kind = 'passkey' AND k.id = t.id AND k.user_id = $1
           ) c
           LEFT JOIN LATERAL (
               SELECT 'key_device'::text AS kind, d.id, d.label
                 FROM approval_devices d
                WHERE c.added_by_type = 'key_device' AND d.id = c.added_by_id AND d.user_id = $1
               UNION ALL
               SELECT 'passkey'::text, k.id, k.label
                 FROM passkeys k
                WHERE c.added_by_type = 'passkey' AND k.id = c.added_by_id AND k.user_id = $1
           ) p ON TRUE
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
            // The direct parent, unless it is the removed one itself.
            through: match (&n.parent_type, n.parent_id, &n.parent_label) {
                (Some(kind), Some(id), Some(label))
                    if !(kind.as_str() == a.as_str() && id == a.id) =>
                {
                    Some(Through {
                        kind: kind.clone(),
                        id,
                        label: label.clone(),
                    })
                }
                _ => None,
            },
        })
        .collect();
    // The earlier keys of the replacement chain (start rows other than `a`).
    let replaced_keys: Vec<ReplacedKey> = nodes
        .iter()
        .filter(|n| n.start && !(n.kind == a.as_str() && n.id == a.id))
        .map(|n| ReplacedKey {
            id: n.id,
            label: n.label.clone(),
            created_at: n.created_at,
            revoked_at: n.revoked_at,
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
    // The label of an authenticator of the tree (every step-up matched below
    // was produced by one of them).
    let labels: Vec<(String, Uuid, String)> = nodes
        .iter()
        .map(|n| (n.kind.clone(), n.id, n.label.clone()))
        .collect();
    let recovery_contact_set_through: Option<NamedContact> =
        sqlx::query_as::<_, (Uuid, String, String, Uuid)>(sqlx::AssertSqlSafe(format!(
            "SELECT c.id, c.username, e.authenticator_type, e.authenticator_id
           FROM users u
           JOIN users c ON c.id = u.recovery_contact_id
           JOIN LATERAL (SELECT e.authenticator_type, e.authenticator_id
                           FROM security_events e
                          WHERE e.subject_id = $1 AND e.event_type = 'step_up_action'
                            AND e.details->>'action' = 'recovery_contact.set'
                            AND {BY_TREE}
                            AND e.created_at = u.recovery_contact_named_at
                          ORDER BY e.id DESC LIMIT 1) e ON TRUE
          WHERE u.id = $1"
        )))
        .bind(user_id)
        .bind(&devices)
        .bind(&passkeys)
        .fetch_optional(&mut *conn)
        .await?
        .map(|(user_id, username, kind, id)| NamedContact {
            user_id,
            username,
            by: set_by(&labels, kind, id),
        });
    // The factors: each change records its own event with the authenticator
    // whose step-up authorised it (same transaction). Named while that is
    // still the factor in force: the password or TOTP generation the event
    // made is the current one; the recovery codes of the current generation
    // were written in the event's transaction and one of them is unused.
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
        &labels,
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
        &labels,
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
                               AND rc.created_at = e.created_at AND rc.used_at IS NULL)
              ORDER BY e.created_at DESC, e.id DESC LIMIT 1"
        ),
        user_id,
        &devices,
        &passkeys,
        &labels,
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
        sqlx::query_as::<_, (Uuid, String, String, Uuid)>(sqlx::AssertSqlSafe(format!(
            "SELECT i.id, i.provider_slug, e.authenticator_type, e.authenticator_id
           FROM user_identities i
           JOIN LATERAL (SELECT e.authenticator_type, e.authenticator_id
                           FROM security_events e
                          WHERE e.subject_id = $1 AND e.event_type = 'step_up_action'
                            AND e.details->>'action' = 'identity.link'
                            AND {BY_TREE}
                            AND e.details->>'target_label' = i.provider_slug
                            AND e.created_at <= i.created_at
                            AND i.created_at < e.created_at + make_interval(secs => $4)
                          ORDER BY e.created_at DESC, e.id DESC LIMIT 1) e ON TRUE
          WHERE i.user_id = $1
          ORDER BY i.created_at, i.id"
        )))
        .bind(user_id)
        .bind(&devices)
        .bind(&passkeys)
        .bind(LINK_WINDOW_SECS as f64)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(|(id, provider, kind, by)| NamedIdentity {
            id,
            provider,
            by: set_by(&labels, kind, by),
        })
        .collect();
    // Where the removed one itself came from (a set-up of the same install
    // after its old key was already revoked replaces nothing; this names what
    // issued it).
    let removed_was_added_through: Option<NamedParent> = sqlx::query_as(
        "WITH authenticators AS (
             SELECT 'key_device'::text AS kind, id, label, state, created_at,
                    added_by_type, added_by_id
               FROM approval_devices WHERE user_id = $1
             UNION ALL
             SELECT 'passkey'::text, id, label, state, created_at, added_by_type, added_by_id
               FROM passkeys WHERE user_id = $1
         )
         SELECT p.kind, p.id, p.label, p.created_at, p.state = 'active' AS active
           FROM authenticators x
           JOIN authenticators p ON p.kind = x.added_by_type AND p.id = x.added_by_id
          WHERE x.kind = $2 AND x.id = $3",
    )
    .bind(user_id)
    .bind(a.as_str())
    .bind(a.id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(Named {
        added_through,
        replaced_keys,
        maybe_added_through,
        removed_was_added_through,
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
    labels: &[(String, Uuid, String)],
) -> sqlx::Result<Option<NamedFactor>> {
    let row: Option<(DateTime<Utc>, String, Uuid)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(user_id)
        .bind(devices)
        .bind(passkeys)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(row.map(|(set_at, kind, id)| NamedFactor {
        set_at,
        by: set_by(labels, kind, id),
    }))
}

/// `by` for an authenticator of the tree, with its label from `labels`.
fn set_by(labels: &[(String, Uuid, String)], kind: String, id: Uuid) -> SetBy {
    let label = labels
        .iter()
        .find(|(k, i, _)| *k == kind && *i == id)
        .map_or_else(String::new, |(_, _, l)| l.clone());
    SetBy { kind, id, label }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `Named` with every field filled (a new field must be added here,
    /// or this does not compile).
    fn full() -> Named {
        let at = Utc::now();
        let entry = NamedAuthenticator {
            kind: "key_device".into(),
            id: Uuid::new_v4(),
            label: "Phone".into(),
            created_at: at,
            through: Some(Through {
                kind: "key_device".into(),
                id: Uuid::new_v4(),
                label: "Old".into(),
            }),
        };
        let by = SetBy {
            kind: "key_device".into(),
            id: Uuid::new_v4(),
            label: "Old".into(),
        };
        let factor = NamedFactor {
            set_at: at,
            by: by.clone(),
        };
        Named {
            added_through: vec![entry.clone()],
            replaced_keys: vec![ReplacedKey {
                id: Uuid::new_v4(),
                label: "Old".into(),
                created_at: at,
                revoked_at: Some(at),
            }],
            maybe_added_through: vec![entry],
            removed_was_added_through: Some(NamedParent {
                kind: "passkey".into(),
                id: Uuid::new_v4(),
                label: "Laptop".into(),
                created_at: at,
                active: true,
            }),
            recovery_contact_set_through: Some(NamedContact {
                user_id: Uuid::new_v4(),
                username: "anna".into(),
                by: by.clone(),
            }),
            password_set_through: Some(factor.clone()),
            totp_set_through: Some(factor.clone()),
            recovery_codes_set_through: Some(factor),
            maybe_identities_linked_through: vec![NamedIdentity {
                id: Uuid::new_v4(),
                provider: "github".into(),
                by,
            }],
        }
    }

    /// Whatever `add_to` writes, a notice copy keeps none of it, and the
    /// elevated admin log keeps all of it but the linked identities.
    /// Computed from what `add_to` wrote, not from a list.
    #[test]
    fn copies_strip_everything_add_to_writes() {
        let mut written = serde_json::json!({});
        full().add_to(&mut written);
        let keys: Vec<String> = written.as_object().unwrap().keys().cloned().collect();
        assert!(keys.len() >= 9, "{keys:?}");

        let mut copy = written.clone();
        strip_for_copy(&mut copy, CopyReader::Copy);
        assert_eq!(copy, serde_json::json!({}), "left in a notice copy");

        let mut log = written.clone();
        strip_for_copy(&mut log, CopyReader::ElevatedAdmin);
        let left: Vec<String> = log.as_object().unwrap().keys().cloned().collect();
        let mut want: Vec<String> = keys
            .into_iter()
            .filter(|k| k != "maybe_identities_linked_through")
            .collect();
        want.sort();
        let mut left = left;
        left.sort();
        assert_eq!(left, want);
    }
}
