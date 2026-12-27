-- 3060: deleting a channel, thread or group DM keeps its messages for the 30-day window (D-1059, DB-3; docs/09
-- "channel/server deletion").
--
-- The table is renamed to `channels_all` and `channels` becomes a view of the rows that are not deleted. Every
-- query that says `channels` therefore hides a deleted channel without knowing about this migration: a query
-- someone forgets shows less, never more. Only code that must still see deleted channels (purge, reaping, staff
-- evidence reads, member self-delete) says `channels_all`.
--
-- `DELETE FROM channels` (the view) does not remove the row: the trigger below retires it through
-- `sr_retire_channel`. The row itself goes only when the purge job deletes it from `channels_all`, after its
-- last message and attachment are gone, or with its server's row.
--
-- LATER MIGRATIONS: a new foreign key or trigger must name `channels_all` (a view cannot be referenced), and a
-- column added to `channels_all` needs `CREATE OR REPLACE VIEW channels` to show up in `channels`.
ALTER TABLE channels ADD COLUMN deleted_at TIMESTAMPTZ;
ALTER TABLE channels RENAME TO channels_all;
CREATE INDEX channels_deleted_idx ON channels_all (deleted_at) WHERE deleted_at IS NOT NULL;
CREATE VIEW channels AS SELECT * FROM channels_all WHERE deleted_at IS NULL;

CREATE FUNCTION sr_retire_channel(p_id BIGINT) RETURNS VOID LANGUAGE plpgsql AS $$
DECLARE
    ref RECORD;
BEGIN
    UPDATE channels_all SET deleted_at = now(), updated_at = now() WHERE id = p_id AND deleted_at IS NULL;
    IF NOT FOUND THEN
        RETURN;
    END IF;

    -- Threads go with their parent.
    PERFORM sr_retire_channel(t.id) FROM channels_all t
        WHERE t.parent_id = p_id AND t.type IN (10, 11, 12) AND t.deleted_at IS NULL;

    -- The server-deletion path (LNG-SSET-073): hidden at once, purged in 30 days; a held message gets no purge
    -- time until its hold is released (D-122).
    UPDATE messages SET visibility = 'user_deleted', pinned = FALSE, deleted_at = now(),
        purge_after = CASE WHEN hold_id IS NULL THEN now() + interval '30 days' END
        WHERE channel_id = p_id AND visibility = 'visible';

    -- A deleted category lets its channels go. Retired threads keep their parent: staff and holds need it.
    UPDATE channels_all SET parent_id = NULL WHERE parent_id = p_id AND deleted_at IS NULL;

    -- Everything else that points at the channel gets what its foreign key promised for a delete (invites,
    -- webhooks, overwrites, pins and bridge maps go; settings are cleared). Read from the catalogue,
    -- so a table added later is covered. `messages` and `attachments` are the evidence and the file list, and
    -- `channel_recipients` says who was in a DM: they stay until the purge job removes the row.
    -- (Every reader of recipients for access or a list goes through `channels` first.)
    FOR ref IN
        SELECT c.conrelid::regclass AS tbl, a.attname AS col, c.confdeltype AS action
        FROM pg_constraint c
        JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = c.conkey[1]
        WHERE c.contype = 'f' AND c.conparentid = 0 AND c.confrelid = 'channels_all'::regclass
          AND c.conrelid NOT IN ('channels_all'::regclass, 'messages'::regclass, 'attachments'::regclass,
                                 'channel_recipients'::regclass)
    LOOP
        IF ref.action = 'c' THEN
            EXECUTE format('DELETE FROM %s WHERE %I = $1', ref.tbl, ref.col) USING p_id;
        ELSIF ref.action = 'n' THEN
            EXECUTE format('UPDATE %s SET %I = NULL WHERE %I = $1', ref.tbl, ref.col, ref.col) USING p_id;
        END IF;
    END LOOP;
END $$;

CREATE FUNCTION sr_channels_view_delete() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM sr_retire_channel(OLD.id);
    RETURN OLD;
END $$;

CREATE TRIGGER channels_soft_delete INSTEAD OF DELETE ON channels
    FOR EACH ROW EXECUTE FUNCTION sr_channels_view_delete();
