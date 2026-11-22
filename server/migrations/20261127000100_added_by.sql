-- Every key device and passkey records which of the account's own
-- authenticators let it in ("added through"), so a removal can name what
-- was added through the removed one.
--
-- * `added_by_type` `key_device` or `passkey` with `added_by_id`: the key
--   device or passkey that issued and confirmed its set-up ("Add a phone"
--   from a phone or from a PC signed in with a passkey), or whose step-up
--   let a passkey be added in a full session.
-- * `added_by_type` `none` (`added_by_id` NULL): it came in another way
--   (registration, an administrator, an account request, the command line).
-- * `added_by_type` NULL: not known (set up before this was recorded, and
--   its set-up row is gone). Every authenticator created from here on records
--   `key_device`, `passkey` or `none`.
--
-- No foreign key: the parent may be either table. Nothing is revoked or
-- changed because of this link; a removal only names the still-active
-- authenticators added through the removed one.
--
-- `approval_devices.replaces_id`: the key device a set-up replaced (the same
-- install set up again; the server revoked the old row in the set-up's own
-- transaction). A removal follows this chain back to the phone's earlier
-- keys. Which live key a set-up replaces follows the install id the claiming
-- phone sends; the server records the result here. An install id alone (its
-- key already removed) links nothing.

ALTER TABLE approval_devices
    ADD COLUMN added_by_type TEXT
        CONSTRAINT approval_devices_added_by_type
        CHECK (added_by_type IN ('key_device', 'passkey', 'none')),
    ADD COLUMN added_by_id UUID,
    ADD CONSTRAINT approval_devices_added_by_pair CHECK (
        CASE WHEN added_by_type IN ('key_device', 'passkey') THEN added_by_id IS NOT NULL
             ELSE added_by_id IS NULL END);

ALTER TABLE passkeys
    ADD COLUMN added_by_type TEXT
        CONSTRAINT passkeys_added_by_type
        CHECK (added_by_type IN ('key_device', 'passkey', 'none')),
    ADD COLUMN added_by_id UUID,
    ADD CONSTRAINT passkeys_added_by_pair CHECK (
        CASE WHEN added_by_type IN ('key_device', 'passkey') THEN added_by_id IS NOT NULL
             ELSE added_by_id IS NULL END);

-- Back-fill from the set-up rows that still exist (ended set-ups are deleted
-- after 30 days). An `own` set-up names its issuer: the issuing key device,
-- or the passkey whose step-up let a PC session issue it. Every other variant
-- has no parent. Then key devices whose own row shows a set-up other than
-- `own` (below). Everything else stays unknown (NULL).
WITH origin AS (
    SELECT e.id, e.subject_id,
           CASE WHEN e.variant <> 'own' THEN 'none'
                WHEN e.issuer_kind = 'key_device' AND e.issuer_device_id IS NOT NULL
                     THEN 'key_device'
                WHEN e.issuer_kind = 'session' AND e.issuer_passkey_id IS NOT NULL
                     THEN 'passkey'
           END AS kind,
           CASE WHEN e.variant <> 'own' THEN NULL
                WHEN e.issuer_kind = 'key_device' THEN e.issuer_device_id
                WHEN e.issuer_kind = 'session' THEN e.issuer_passkey_id
           END AS parent
      FROM enrollments e
)
UPDATE approval_devices d
   SET added_by_type = o.kind,
       added_by_id = CASE WHEN o.kind IN ('key_device', 'passkey') THEN o.parent END
  FROM origin o
 WHERE o.id = d.enrollment_id
   AND o.subject_id = d.user_id
   AND o.kind IS NOT NULL
   AND d.added_by_type IS NULL;

WITH origin AS (
    SELECT e.id, e.subject_id,
           CASE WHEN e.variant <> 'own' THEN 'none'
                WHEN e.issuer_kind = 'key_device' AND e.issuer_device_id IS NOT NULL
                     THEN 'key_device'
                WHEN e.issuer_kind = 'session' AND e.issuer_passkey_id IS NOT NULL
                     THEN 'passkey'
           END AS kind,
           CASE WHEN e.variant <> 'own' THEN NULL
                WHEN e.issuer_kind = 'key_device' THEN e.issuer_device_id
                WHEN e.issuer_kind = 'session' THEN e.issuer_passkey_id
           END AS parent
      FROM enrollments e
)
UPDATE passkeys p
   SET added_by_type = o.kind,
       added_by_id = CASE WHEN o.kind IN ('key_device', 'passkey') THEN o.parent END
  FROM origin o
 WHERE o.id = p.enrollment_id
   AND o.subject_id = p.user_id
   AND o.kind IS NOT NULL
   AND p.added_by_type IS NULL;

-- A key device records how it was enrolled (`enrolled_via`, written from the
-- set-up's variant). Only an `own` set-up has a parent, so every other key
-- device has none, also when its set-up row is gone. A passkey row records
-- only its set-up row (above); without it, its origin stays unknown.
UPDATE approval_devices
   SET added_by_type = 'none', added_by_id = NULL
 WHERE added_by_type IS NULL
   AND enrolled_via <> 'own';

-- The key a set-up replaced. Exact for existing rows: the old row was revoked
-- in the transaction that created the new one (equal transaction time), same
-- account and install, with the revoke reason a replacement by that set-up's
-- variant records (`own`/`registration` -> `owner`, else the variant).
ALTER TABLE approval_devices ADD COLUMN replaces_id UUID;

UPDATE approval_devices n
   SET replaces_id = o.id
  FROM approval_devices o
 WHERE o.user_id = n.user_id
   AND o.device_id = n.device_id
   AND o.id <> n.id
   AND o.state = 'revoked'
   AND o.revoked_at = n.created_at
   AND o.revoke_reason = CASE n.enrolled_via
                             WHEN 'own' THEN 'owner'
                             WHEN 'registration' THEN 'owner'
                             ELSE n.enrolled_via
                         END;

-- Children of an authenticator, for the removal notice.
CREATE INDEX idx_approval_devices_added_by ON approval_devices (user_id, added_by_id)
    WHERE added_by_id IS NOT NULL;
CREATE INDEX idx_passkeys_added_by ON passkeys (user_id, added_by_id)
    WHERE added_by_id IS NOT NULL;
