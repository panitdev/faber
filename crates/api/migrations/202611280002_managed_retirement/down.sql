DROP INDEX project_managed_retired;
DROP INDEX project_managed_last_used;
ALTER TABLE project DROP COLUMN last_used_at;
