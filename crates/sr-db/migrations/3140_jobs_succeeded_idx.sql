-- The hourly removal of old finished job rows (`jobs::purge_succeeded`) finds them by age.
CREATE INDEX jobs_succeeded_idx ON jobs (finished_at) WHERE state = 'succeeded';
