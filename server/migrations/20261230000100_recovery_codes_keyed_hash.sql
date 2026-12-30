-- Recovery codes are stored as a keyed hash (HMAC-SHA256 under the server
-- key, `SecretPurpose::RecoveryCode`) of the account id and the code, so a
-- code is found with one indexed lookup. Codes made before this migration
-- cannot be converted and end here; people create new ones under Settings.
--
-- Every account's code generation goes up as well, as it does whenever a set
-- ends. An account request that was started with one of the old codes recorded
-- the old generation, so it ends (`void`) when it is finished and has to be
-- started again. The generation is only ever compared for equality (with the
-- codes' rows and with such a request), so a step without a new set is fine:
-- the account simply has no codes until it creates new ones.

DELETE FROM recovery_codes;

UPDATE users SET recovery_codes_generation = recovery_codes_generation + 1;

DROP INDEX recovery_codes_unused;

ALTER TABLE recovery_codes DROP COLUMN code_hash;
ALTER TABLE recovery_codes
    ADD COLUMN code_hash BYTEA NOT NULL CHECK (octet_length(code_hash) = 32);

CREATE INDEX recovery_codes_unused
    ON recovery_codes (user_id, generation, code_hash) WHERE used_at IS NULL;
