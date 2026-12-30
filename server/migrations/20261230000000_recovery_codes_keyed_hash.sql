-- Recovery codes are stored as a keyed hash (HMAC-SHA256 under the server
-- key, `SecretPurpose::RecoveryCode`) of the account id and the code, so a
-- code is found with one indexed lookup. Codes made before this migration
-- cannot be converted and end here; people create new ones under Settings.

DELETE FROM recovery_codes;

DROP INDEX recovery_codes_unused;

ALTER TABLE recovery_codes DROP COLUMN code_hash;
ALTER TABLE recovery_codes
    ADD COLUMN code_hash BYTEA NOT NULL CHECK (octet_length(code_hash) = 32);

CREATE INDEX recovery_codes_unused
    ON recovery_codes (user_id, generation, code_hash) WHERE used_at IS NULL;
