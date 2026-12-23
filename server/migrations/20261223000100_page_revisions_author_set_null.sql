-- Deleting a person keeps the page revisions they wrote, without the author.
-- `page_revisions.created_by` had no delete action, so an account with a
-- revision could not be deleted; `pages.created_by` is already SET NULL.
ALTER TABLE page_revisions
    DROP CONSTRAINT page_revisions_created_by_fkey,
    ADD CONSTRAINT page_revisions_created_by_fkey
        FOREIGN KEY (created_by) REFERENCES users(id) ON DELETE SET NULL;
