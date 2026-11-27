-- When an app last called for its managed project. Faber can only notice a
-- disconnect when the app presents a token, so an app that simply stops
-- calling leaves its project idle, and a sweep retires projects idle for
-- long enough. It is written coarsely (at most about once an hour per
-- project), not on every request.
-- Existing projects start counting from now, so a deploy does not retire
-- one an app is still using.
ALTER TABLE project ADD COLUMN last_used_at timestamptz NOT NULL DEFAULT now();

-- The sweep's two questions: which live managed projects went idle, and
-- which retired ones are past keeping.
CREATE INDEX project_managed_last_used
  ON project (last_used_at)
  WHERE managed_by_client IS NOT NULL AND retired_at IS NULL;
CREATE INDEX project_managed_retired
  ON project (retired_at)
  WHERE retired_at IS NOT NULL;
