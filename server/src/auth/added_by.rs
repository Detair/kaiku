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
/// step-up's commit, and the provider exchange and the one-time link code (at
/// most [`crate::auth::oidc::OIDC_LINK_TTL_SECS`]) follow, so twice that.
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

/// The account's key devices and passkeys (`$1`), all states, as the walk
/// needs them.
const ACCOUNT_ROWS: &str = "SELECT 'key_device'::text AS kind, id, label, state, created_at,
                                   revoked_at, added_by_type, added_by_id, replaces_id
                              FROM approval_devices WHERE user_id = $1
                            UNION ALL
                            SELECT 'passkey'::text, id, label, state, created_at,
                                   revoked_at, added_by_type, added_by_id, NULL::uuid
                              FROM passkeys WHERE user_id = $1";

/// One key device (`replaces_id` set only here) or passkey of the account,
/// as `named_by_removal` reads it.
#[derive(sqlx::FromRow, Clone)]
struct AccountRow {
    kind: String,
    id: Uuid,
    label: String,
    state: String,
    created_at: DateTime<Utc>,
    revoked_at: Option<DateTime<Utc>>,
    added_by_type: Option<String>,
    added_by_id: Option<Uuid>,
    replaces_id: Option<Uuid>,
}

/// The tree a removal of `(kind, id)` walks, over the account's `rows`.
///
/// The start set is `(kind, id)` (whether or not it is a row of the
/// account) and, transitively, the key device a key device of the account
/// replaced, when that is a key device of the account too. The tree is the
/// start set and every row whose `(added_by_type, added_by_id)` names a node
/// of the tree (also a node that is not a row of the account). Each node
/// that is a row comes out once, with whether it is in the start set and
/// its parent when the parent is a row; ordered by creation time, then id.
/// Each row is visited at most once, so wrong data with a cycle cannot loop.
fn walk(rows: &[AccountRow], kind: &str, id: Uuid) -> Vec<Node> {
    use std::collections::{HashMap, HashSet, VecDeque};
    let by_key: HashMap<(&str, Uuid), &AccountRow> =
        rows.iter().map(|r| ((r.kind.as_str(), r.id), r)).collect();
    let mut children: HashMap<(&str, Uuid), Vec<&AccountRow>> = HashMap::new();
    for r in rows {
        if let (Some(t), Some(p)) = (r.added_by_type.as_deref(), r.added_by_id) {
            children.entry((t, p)).or_default().push(r);
        }
    }
    // The start set: `(kind, id)` and the keys it replaced.
    let mut start: HashSet<(&str, Uuid)> = HashSet::new();
    start.insert((kind, id));
    let mut queue: VecDeque<(&str, Uuid)> = VecDeque::from([(kind, id)]);
    let mut tree: Vec<(&str, Uuid)> = Vec::new();
    while let Some(node) = queue.pop_front() {
        tree.push(node);
        if node.0 != "key_device" {
            continue;
        }
        let replaced = by_key
            .get(&node)
            .and_then(|d| d.replaces_id)
            .filter(|r| by_key.contains_key(&("key_device", *r)));
        if let Some(r) = replaced {
            if start.insert(("key_device", r)) {
                queue.push_back(("key_device", r));
            }
        }
    }
    // The tree below the start set.
    let mut seen: HashSet<(&str, Uuid)> = start.clone();
    let mut i = 0;
    while i < tree.len() {
        let node = tree[i];
        i += 1;
        for c in children.get(&node).into_iter().flatten() {
            let key = (c.kind.as_str(), c.id);
            if seen.insert(key) {
                tree.push(key);
            }
        }
    }
    let mut nodes: Vec<Node> = tree
        .iter()
        .filter_map(|key| by_key.get(key))
        .map(|r| {
            let parent = match (r.added_by_type.as_deref(), r.added_by_id) {
                (Some(t), Some(p)) => by_key.get(&(t, p)),
                _ => None,
            };
            Node {
                kind: r.kind.clone(),
                id: r.id,
                label: r.label.clone(),
                state: r.state.clone(),
                created_at: r.created_at,
                revoked_at: r.revoked_at,
                start: start.contains(&(r.kind.as_str(), r.id)),
                parent_type: parent.map(|p| p.kind.clone()),
                parent_id: parent.map(|p| p.id),
                parent_label: parent.map(|p| p.label.clone()),
            }
        })
        .collect();
    nodes.sort_by_key(|n| (n.created_at, n.id));
    nodes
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
    // The walk: one read of the account's phones and passkeys; the start
    // set, the tree below it and each node's parent are worked out in
    // memory (`walk`). The cost of this step grows with the number of rows
    // read and does not depend on a query plan.
    let rows: Vec<AccountRow> = sqlx::query_as(ACCOUNT_ROWS)
        .bind(user_id)
        .fetch_all(&mut *conn)
        .await?;
    let nodes = walk(&rows, a.as_str(), a.id);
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

    // ------------------------------------------------------------------
    // The in-memory walk returns exactly what the recursive statement it
    // replaced returned, on generated data (fixed seed).
    // ------------------------------------------------------------------

    /// The recursive statement the walk replaced, unchanged (`$1` user,
    /// `$2` kind, `$3` id); the reference for `walk`.
    const REFERENCE_WALK: &str = "WITH RECURSIVE authenticators AS (
             SELECT 'key_device'::text AS kind, id, label, state, created_at, revoked_at,
                    added_by_type, added_by_id
               FROM approval_devices WHERE user_id = $1
             UNION ALL
             SELECT 'passkey'::text, id, label, state, created_at, revoked_at,
                    added_by_type, added_by_id
               FROM passkeys WHERE user_id = $1
         ), start(kind, id) AS (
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
               JOIN authenticators c ON c.added_by_type = t.kind AND c.added_by_id = t.id
         )
         SELECT c.kind, c.id, c.label, c.state, c.created_at, c.revoked_at,
                EXISTS (SELECT 1 FROM start s WHERE s.kind = c.kind AND s.id = c.id) AS start,
                p.kind AS parent_type, p.id AS parent_id, p.label AS parent_label
           FROM tree t
           JOIN authenticators c ON c.kind = t.kind AND c.id = t.id
           LEFT JOIN authenticators p ON p.kind = c.added_by_type AND p.id = c.added_by_id
          ORDER BY c.created_at, c.id";

    /// A small deterministic generator (xorshift64*).
    struct Gen(u64);

    impl Gen {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        fn chance(&mut self, percent: u64) -> bool {
            self.below(100) < percent
        }
        fn pick<T: Copy>(&mut self, items: &[T]) -> T {
            items[self.below(items.len() as u64) as usize]
        }
        fn uuid(&mut self) -> Uuid {
            Uuid::from_u64_pair(self.next(), self.next())
        }
    }

    /// One generated row (`user`, kind, id, origin, replaced key, ...).
    struct GenRow {
        user: Uuid,
        kind: &'static str,
        id: Uuid,
        state: &'static str,
        created_at: DateTime<Utc>,
        added_by_type: Option<String>,
        added_by_id: Option<Uuid>,
        replaces_id: Option<Uuid>,
    }

    /// A forest of 2–4 accounts with key devices and passkeys in every
    /// state, creation times with ties, origins NULL / `none` / either kind
    /// in the same account / another account / a missing id / itself /
    /// an unknown type, and replaced keys NULL / the same account (chains
    /// and cycles) / another account / a missing id / itself.
    fn forest(g: &mut Gen) -> Vec<GenRow> {
        let base = DateTime::parse_from_rfc3339("2026-11-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let users: Vec<Uuid> = (0..2 + g.below(3)).map(|_| g.uuid()).collect();
        let mut rows: Vec<GenRow> = Vec::new();
        for &user in &users {
            for (kind, max) in [("key_device", 13), ("passkey", 8)] {
                for _ in 0..g.below(max) {
                    // Now and then a passkey shares a key device's id.
                    let id = match rows.iter().filter(|r| r.kind == "key_device").count() {
                        n if kind == "passkey" && n > 0 && g.chance(5) => {
                            let k = g.below(n as u64) as usize;
                            let id = rows
                                .iter()
                                .filter(|r| r.kind == "key_device")
                                .nth(k)
                                .unwrap()
                                .id;
                            if rows.iter().any(|r| r.kind == "passkey" && r.id == id) {
                                g.uuid()
                            } else {
                                id
                            }
                        }
                        _ => g.uuid(),
                    };
                    rows.push(GenRow {
                        user,
                        kind,
                        id,
                        state: g.pick(&["active", "revoked", "pending"]),
                        created_at: base + chrono::Duration::minutes(g.below(8) as i64),
                        added_by_type: None,
                        added_by_id: None,
                        replaces_id: None,
                    });
                }
            }
        }
        let n = rows.len();
        for i in 0..n {
            let user = rows[i].user;
            let own: Vec<usize> = (0..n).filter(|&j| rows[j].user == user).collect();
            let other: Vec<usize> = (0..n).filter(|&j| rows[j].user != user).collect();
            let (t, p): (Option<String>, Option<Uuid>) = match g.below(10) {
                0 | 1 => (None, None),
                2 => (Some("none".into()), None),
                3..=5 => {
                    let j = own[g.below(own.len() as u64) as usize];
                    (Some(rows[j].kind.into()), Some(rows[j].id))
                }
                6 => {
                    // The other kind of a row of the same account.
                    let j = own[g.below(own.len() as u64) as usize];
                    let k = if rows[j].kind == "key_device" {
                        "passkey"
                    } else {
                        "key_device"
                    };
                    (Some(k.into()), Some(rows[j].id))
                }
                7 if !other.is_empty() => {
                    let j = other[g.below(other.len() as u64) as usize];
                    (Some(rows[j].kind.into()), Some(rows[j].id))
                }
                8 => (
                    Some(g.pick(&["key_device", "passkey"]).into()),
                    Some(g.uuid()),
                ),
                9 if g.chance(50) => (Some(rows[i].kind.into()), Some(rows[i].id)),
                _ => (
                    Some(g.pick(&["foo", "none"]).into()),
                    if g.chance(50) {
                        Some(rows[own[0]].id)
                    } else {
                        None
                    },
                ),
            };
            rows[i].added_by_type = t;
            rows[i].added_by_id = p;
            if rows[i].kind == "key_device" {
                let own_dev: Vec<usize> = own
                    .iter()
                    .copied()
                    .filter(|&j| rows[j].kind == "key_device")
                    .collect();
                rows[i].replaces_id = match g.below(10) {
                    0..=3 => None,
                    4..=6 => Some(rows[own_dev[g.below(own_dev.len() as u64) as usize]].id),
                    7 if !other.is_empty() => {
                        Some(rows[other[g.below(other.len() as u64) as usize]].id)
                    }
                    8 => Some(g.uuid()),
                    _ => Some(rows[i].id),
                };
            }
        }
        rows
    }

    async fn insert(pool: &sqlx::PgPool, rows: &[GenRow]) {
        for kind in ["key_device", "passkey"] {
            let rs: Vec<&GenRow> = rows.iter().filter(|r| r.kind == kind).collect();
            let ids: Vec<Uuid> = rs.iter().map(|r| r.id).collect();
            let users: Vec<Uuid> = rs.iter().map(|r| r.user).collect();
            let states: Vec<&str> = rs.iter().map(|r| r.state).collect();
            let at: Vec<DateTime<Utc>> = rs.iter().map(|r| r.created_at).collect();
            let types: Vec<Option<String>> = rs.iter().map(|r| r.added_by_type.clone()).collect();
            let parents: Vec<Option<Uuid>> = rs.iter().map(|r| r.added_by_id).collect();
            let replaces: Vec<Option<Uuid>> = rs.iter().map(|r| r.replaces_id).collect();
            let sql = if kind == "key_device" {
                "INSERT INTO approval_devices
                    (id, user_id, device_id, public_key, public_key_hash, uv_class, label, state,
                     enrolled_via, activated_at, revoked_at, revoke_reason, added_by_type,
                     added_by_id, replaces_id, created_at)
                 SELECT id, u, gen_random_uuid(), '\\x01'::bytea, sha256(id::text::bytea),
                        'per_use', 'D ' || id::text, st, 'own', at,
                        CASE WHEN st = 'revoked' THEN at END,
                        CASE WHEN st = 'revoked' THEN 'owner' END, t, p, r, at
                   FROM unnest($1::uuid[], $2::uuid[], $3::text[], $4::timestamptz[],
                               $5::text[], $6::uuid[], $7::uuid[]) AS x(id, u, st, at, t, p, r)"
            } else {
                "INSERT INTO passkeys
                    (id, user_id, credential_id, credential, label, backup_eligible,
                     backup_state, state, ready_at, revoked_at, added_by_type, added_by_id,
                     created_at)
                 SELECT id, u, sha256(id::text::bytea), '{}'::jsonb, 'P ' || id::text, false,
                        false, st, CASE WHEN st = 'pending' THEN at END,
                        CASE WHEN st = 'revoked' THEN at END, t, p, at
                   FROM unnest($1::uuid[], $2::uuid[], $3::text[], $4::timestamptz[],
                               $5::text[], $6::uuid[], $7::uuid[]) AS x(id, u, st, at, t, p, r)"
            };
            sqlx::query(sql)
                .bind(&ids)
                .bind(&users)
                .bind(&states)
                .bind(&at)
                .bind(&types)
                .bind(&parents)
                .bind(&replaces)
                .execute(pool)
                .await
                .unwrap();
        }
    }

    type Row = (
        String,
        Uuid,
        String,
        String,
        DateTime<Utc>,
        Option<DateTime<Utc>>,
        bool,
        Option<String>,
        Option<Uuid>,
        Option<String>,
    );

    fn rows_of(nodes: Vec<Node>) -> Vec<Row> {
        nodes
            .into_iter()
            .map(|n| {
                (
                    n.kind,
                    n.id,
                    n.label,
                    n.state,
                    n.created_at,
                    n.revoked_at,
                    n.start,
                    n.parent_type,
                    n.parent_id,
                    n.parent_label,
                )
            })
            .collect()
    }

    /// The same rows in the same order; rows that tie on (created_at, id)
    /// (a passkey sharing a key device's id) in either order.
    fn same(reference: &[Row], walked: &[Row]) -> bool {
        let keys = |v: &[Row]| v.iter().map(|r| (r.4, r.1)).collect::<Vec<_>>();
        let mut a = reference.to_vec();
        let mut b = walked.to_vec();
        a.sort_by(|x, y| (x.4, x.1, &x.0).cmp(&(y.4, y.1, &y.0)));
        b.sort_by(|x, y| (x.4, x.1, &x.0).cmp(&(y.4, y.1, &y.0)));
        keys(reference) == keys(walked) && a == b
    }

    /// Generated forests: for every start point the walk over the account's
    /// rows equals the recursive statement. The foreign keys to `users` and
    /// the checks on the origin columns are dropped so that rows can name
    /// accounts that do not exist and carry unknown or odd origins.
    #[sqlx::test]
    async fn walk_equals_the_recursive_statement(pool: sqlx::PgPool) {
        for sql in [
            "ALTER TABLE approval_devices DROP CONSTRAINT approval_devices_user_id_fkey",
            "ALTER TABLE passkeys DROP CONSTRAINT passkeys_user_id_fkey",
            "ALTER TABLE approval_devices DROP CONSTRAINT approval_devices_added_by_type",
            "ALTER TABLE approval_devices DROP CONSTRAINT approval_devices_added_by_pair",
            "ALTER TABLE passkeys DROP CONSTRAINT passkeys_added_by_type",
            "ALTER TABLE passkeys DROP CONSTRAINT passkeys_added_by_pair",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        let forests: u64 = std::env::var("WALK_FORESTS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(250);
        let mut g = Gen(0x5eed_2026_1129_0001);
        let mut conn = pool.acquire().await.unwrap();
        let (mut starts, mut non_empty, mut compared, mut mismatches) = (0, 0, 0, Vec::new());
        for f in 0..forests {
            let rows = forest(&mut g);
            insert(&pool, &rows).await;
            if f % 3 == 2 {
                sqlx::query("ANALYZE approval_devices, passkeys")
                    .execute(&mut *conn)
                    .await
                    .unwrap();
            }
            let mut users: Vec<Uuid> = rows.iter().map(|r| r.user).collect();
            users.dedup();
            users.push(g.uuid()); // an account that does not exist
            for &user in &users {
                let account: Vec<AccountRow> = sqlx::query_as(ACCOUNT_ROWS)
                    .bind(user)
                    .fetch_all(&mut *conn)
                    .await
                    .unwrap();
                let mut points: Vec<(String, Uuid)> = Vec::new();
                for r in &rows {
                    let wrong = if r.kind == "key_device" {
                        "passkey"
                    } else {
                        "key_device"
                    };
                    if r.user == user {
                        points.push((r.kind.into(), r.id));
                        if g.chance(30) {
                            points.push((wrong.into(), r.id));
                        }
                    } else if g.chance(8) {
                        points.push((r.kind.into(), r.id));
                    }
                }
                points.push(("key_device".into(), g.uuid()));
                points.push(("passkey".into(), g.uuid()));
                if let Some(r) = rows.iter().find(|r| r.user == user) {
                    for k in ["foo", "none", ""] {
                        points.push((k.into(), r.id));
                    }
                }
                for (kind, id) in points {
                    let reference: Vec<Node> = sqlx::query_as(REFERENCE_WALK)
                        .bind(user)
                        .bind(&kind)
                        .bind(id)
                        .fetch_all(&mut *conn)
                        .await
                        .unwrap();
                    let reference = rows_of(reference);
                    let walked = rows_of(walk(&account, &kind, id));
                    starts += 1;
                    compared += reference.len();
                    if !reference.is_empty() {
                        non_empty += 1;
                    }
                    if !same(&reference, &walked) {
                        mismatches.push(format!(
                            "forest {f} user {user} start ({kind}, {id}):\n  reference {reference:?}\n  walk      {walked:?}"
                        ));
                    }
                }
            }
        }
        eprintln!(
            "walk vs statement: {forests} forests, {starts} start points, {non_empty} non-empty, \
             {compared} rows compared, {} mismatches",
            mismatches.len()
        );
        assert!(
            mismatches.is_empty(),
            "{} of {starts} differ; first: {}",
            mismatches.len(),
            mismatches[0]
        );
        assert!(
            non_empty > starts / 3,
            "too few non-empty results: {non_empty}"
        );
    }
}
