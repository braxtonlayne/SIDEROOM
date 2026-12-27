-- 3111 (p116, D-1074): `transcode_jobs.kind` grows `probe`. A transcode worker runs ffprobe on the original
-- and returns its JSON, so the server image needs no ffprobe.
ALTER TABLE transcode_jobs DROP CONSTRAINT transcode_jobs_kind_check;
ALTER TABLE transcode_jobs ADD CONSTRAINT transcode_jobs_kind_check
    CHECK (kind IN ('proxy', 'ladder', 'remux', 'mount_transcode', 'probe'));
