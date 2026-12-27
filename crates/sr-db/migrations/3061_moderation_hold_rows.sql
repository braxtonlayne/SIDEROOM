-- 3061: legal holds stack (p2-moderation-2). A row's `hold_id` names one hold; this table records every active
-- hold that covers the row, so releasing one hands the row to another instead of unfreezing it. `hold_id IS NOT
-- NULL` stays what every purge path and delete trigger reads. Rows leave this table when their hold is released.
CREATE TABLE moderation_hold_rows (
    hold_id  BIGINT NOT NULL REFERENCES moderation_holds (id) ON DELETE CASCADE,
    kind     TEXT NOT NULL CHECK (kind IN ('messages', 'attachments', 'submissions', 'reading_series',
                                           'reading_chapters', 'video_titles', 'video_episodes', 'status_rings')),
    row_id   BIGINT NOT NULL,
    PRIMARY KEY (hold_id, kind, row_id)
);
CREATE INDEX moderation_hold_rows_row_idx ON moderation_hold_rows (kind, row_id);

-- What the active holds freeze today.
INSERT INTO moderation_hold_rows (hold_id, kind, row_id)
SELECT x.hold_id, x.kind, x.id
FROM (
    SELECT hold_id, 'messages' AS kind, id FROM messages WHERE hold_id IS NOT NULL
    UNION ALL SELECT hold_id, 'attachments', id FROM attachments WHERE hold_id IS NOT NULL
    UNION ALL SELECT hold_id, 'submissions', id FROM submissions WHERE hold_id IS NOT NULL
    UNION ALL SELECT hold_id, 'reading_series', id FROM reading_series WHERE hold_id IS NOT NULL
    UNION ALL SELECT hold_id, 'reading_chapters', id FROM reading_chapters WHERE hold_id IS NOT NULL
    UNION ALL SELECT hold_id, 'video_titles', id FROM video_titles WHERE hold_id IS NOT NULL
    UNION ALL SELECT hold_id, 'video_episodes', id FROM video_episodes WHERE hold_id IS NOT NULL
    UNION ALL SELECT hold_id, 'status_rings', id FROM status_rings WHERE hold_id IS NOT NULL
) x
JOIN moderation_holds h ON h.id = x.hold_id AND h.released_at IS NULL;

-- A takedown item whose content an earlier hold already froze got no hold of its own, so releasing that hold
-- would unfreeze content a notice still covers. Give each such live item one. It is the staff member's (not a
-- system hold, which dismissing the case would release). The id is time-based like the server's own.
WITH orphan AS (
    SELECT i.id AS item_id, i.kind, i.target_id, n.case_id, COALESCE(n.removed_by, n.entered_by) AS staff_id,
           sr_snowflake_floor(now()) + row_number() OVER (ORDER BY i.id) AS hold_id
    FROM takedown_items i JOIN takedown_notices n ON n.id = i.notice_id
    WHERE i.hold_id IS NULL AND i.state IN ('held', 'disabled') AND i.kind <> 'storage_object'
      AND n.case_id IS NOT NULL
), made AS (
    INSERT INTO moderation_holds (id, reason, created_by, case_id, case_ref, scope_kind, scope_id)
    SELECT hold_id, 'Takedown notice', staff_id, case_id, case_id::text, kind, target_id FROM orphan
)
UPDATE takedown_items i SET hold_id = o.hold_id FROM orphan o WHERE i.id = o.item_id;

-- A surviving hold whose scope partly overlapped an earlier one never recorded the shared rows. Its scope says
-- which they are, for every scope but a member's time window (the window was not stored).
INSERT INTO moderation_hold_rows (hold_id, kind, row_id)
SELECT h.id, x.kind, x.row_id
FROM moderation_holds h
JOIN (
    SELECT 'message' AS scope_kind, id AS scope_id, 'messages' AS kind, id AS row_id FROM messages
    UNION ALL SELECT 'message', message_id, 'attachments', id FROM attachments WHERE message_id IS NOT NULL
    UNION ALL SELECT 'attachment', id, 'attachments', id FROM attachments
    UNION ALL SELECT 'submission', id, 'submissions', id FROM submissions
    UNION ALL SELECT 'library_series', id, 'reading_series', id FROM reading_series
    UNION ALL SELECT 'library_series', series_id, 'reading_chapters', id FROM reading_chapters
    UNION ALL SELECT 'library_chapter', id, 'reading_chapters', id FROM reading_chapters
    UNION ALL SELECT 'status_ring', id, 'status_rings', id FROM status_rings
    UNION ALL SELECT 'cinema_title', id, 'video_titles', id FROM video_titles
    UNION ALL SELECT 'cinema_title', title_id, 'video_episodes', id FROM video_episodes
    UNION ALL SELECT 'cinema_episode', id, 'video_episodes', id FROM video_episodes
) x ON x.scope_kind = h.scope_kind AND x.scope_id = h.scope_id
WHERE h.released_at IS NULL
ON CONFLICT DO NOTHING;

-- A row whose earlier hold was released before this upgrade may be covered by one of the holds above.
UPDATE messages x SET hold_id = r.hold_id FROM moderation_hold_rows r
    WHERE r.kind = 'messages' AND r.row_id = x.id AND x.hold_id IS NULL;
UPDATE attachments x SET hold_id = r.hold_id FROM moderation_hold_rows r
    WHERE r.kind = 'attachments' AND r.row_id = x.id AND x.hold_id IS NULL;
UPDATE submissions x SET hold_id = r.hold_id FROM moderation_hold_rows r
    WHERE r.kind = 'submissions' AND r.row_id = x.id AND x.hold_id IS NULL;
UPDATE reading_series x SET hold_id = r.hold_id FROM moderation_hold_rows r
    WHERE r.kind = 'reading_series' AND r.row_id = x.id AND x.hold_id IS NULL;
UPDATE reading_chapters x SET hold_id = r.hold_id FROM moderation_hold_rows r
    WHERE r.kind = 'reading_chapters' AND r.row_id = x.id AND x.hold_id IS NULL;
UPDATE video_titles x SET hold_id = r.hold_id FROM moderation_hold_rows r
    WHERE r.kind = 'video_titles' AND r.row_id = x.id AND x.hold_id IS NULL;
UPDATE video_episodes x SET hold_id = r.hold_id FROM moderation_hold_rows r
    WHERE r.kind = 'video_episodes' AND r.row_id = x.id AND x.hold_id IS NULL;
UPDATE status_rings x SET hold_id = r.hold_id FROM moderation_hold_rows r
    WHERE r.kind = 'status_rings' AND r.row_id = x.id AND x.hold_id IS NULL;
