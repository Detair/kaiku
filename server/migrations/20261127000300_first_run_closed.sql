-- New servers start with registration closed; the first account needs the
-- one-time setup code (`server_config.setup_code`, a keyed hash and its
-- expiry, or null). A server that has an account of a person (the system
-- account and bots do not count) or has completed set-up keeps its policy.

UPDATE server_config SET value = '"closed"'::jsonb, updated_at = NOW()
 WHERE key = 'registration_policy'
   AND NOT EXISTS (SELECT 1 FROM users WHERE NOT is_system AND NOT is_bot)
   AND (SELECT value FROM server_config WHERE key = 'setup_complete') = 'false'::jsonb;

INSERT INTO server_config (key, value) VALUES ('setup_code', 'null'::jsonb)
ON CONFLICT (key) DO NOTHING;
