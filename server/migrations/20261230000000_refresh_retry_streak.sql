-- Bounds how long two holders of one refresh token can stay in step: counts
-- the consecutive generations whose predecessor was presented again. Too many
-- in a row is reuse, not a run of lost responses (`auth/refresh.rs`).

ALTER TABLE sessions
    ADD COLUMN refresh_retry_streak INTEGER NOT NULL DEFAULT 0;
