-- D-1060: a push subscription belongs to the session that registered it, and is pushed to only while
-- that session is live and the account active. Existing rows name no session: they are deleted, and
-- the device registers again. Deleting a session row (D-1061) takes its subscriptions with it.
DELETE FROM push_subscriptions;
ALTER TABLE push_subscriptions
    ADD COLUMN session_id BIGINT NOT NULL REFERENCES sessions (id) ON DELETE CASCADE;
CREATE INDEX push_subscriptions_session_idx ON push_subscriptions (session_id);
-- The daily session purge finds revoked rows by this (expired ones by sessions_expires_idx).
CREATE INDEX sessions_revoked_idx ON sessions (revoked_at) WHERE revoked_at IS NOT NULL;
