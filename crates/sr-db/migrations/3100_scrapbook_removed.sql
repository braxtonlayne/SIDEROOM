-- Wave 116 (P3ACCOUNT-3): a Scrapbook entry that somebody removed stays removed.
--
-- One row per removed message. The reaction trigger skips these; "Send to Scrapbook" by hand clears the
-- row. Only the two ids are kept, never the text or the author.

CREATE TABLE scrapbook_removed (
    guild_id   BIGINT NOT NULL REFERENCES guilds (id) ON DELETE CASCADE,
    message_id BIGINT NOT NULL,
    removed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (guild_id, message_id)
);
