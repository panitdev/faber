DROP TRIGGER workspace_managed_no_members ON workspace_member;
DROP FUNCTION refuse_managed_membership();

-- Managed projects cannot be told apart from a user's own without these
-- columns, so they go; their workspaces and sessions go with them.
DELETE FROM project WHERE managed_by_client IS NOT NULL;

ALTER TABLE workspace
  DROP CONSTRAINT workspace_managed_project,
  DROP COLUMN project_id,
  DROP CONSTRAINT workspace_kind_check;
ALTER TABLE workspace
  ADD CONSTRAINT workspace_kind_check CHECK (kind IN ('user', 'common'));

DROP INDEX project_name_per_owner;
ALTER TABLE project
  ADD CONSTRAINT project_name_per_owner UNIQUE (owner_id, name);

DROP INDEX project_one_live_per_client;
ALTER TABLE project
  DROP CONSTRAINT project_retired_is_managed,
  DROP CONSTRAINT project_client_not_blank,
  DROP COLUMN retired_at,
  DROP COLUMN managed_by_client;
