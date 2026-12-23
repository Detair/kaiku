-- Deleting a person never deletes the servers they own.
-- `guilds.owner_id` was ON DELETE CASCADE. The admin route and the deletion
-- worker check for owned servers and answer or skip; this constraint is the
-- safeguard for every other path. Delete the server first.
ALTER TABLE guilds
    DROP CONSTRAINT guilds_owner_id_fkey,
    ADD CONSTRAINT guilds_owner_id_fkey
        FOREIGN KEY (owner_id) REFERENCES users(id) ON DELETE RESTRICT;
