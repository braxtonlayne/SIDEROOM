-- 3110 (p116, LC-8): the multipart upload of a Cinema original, kept while it is unfinished so the media sweep
-- can abort it when the slot expires. NULL for rows from before this and once the upload completes.
ALTER TABLE video_assets ADD COLUMN multipart_upload_id TEXT;
CREATE INDEX video_assets_abandoned_upload_idx ON video_assets (updated_at, id)
    WHERE multipart_upload_id IS NOT NULL;
