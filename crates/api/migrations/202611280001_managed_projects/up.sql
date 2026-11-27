-- Managed projects: the one project a third-party app gets in a user's
-- account, which the user never sees.
--
-- `managed_by_client` is the OAuth client id of the app that holds it; NULL
-- is an ordinary project the user made. A retired project is one whose app
-- the user disconnected: it is kept for a while and never reused, so a
-- reconnected app gets a fresh one, which is why only live projects count
-- toward one per user and app.
ALTER TABLE project
  ADD COLUMN managed_by_client text,
  ADD COLUMN retired_at timestamptz,
  ADD CONSTRAINT project_client_not_blank
    CHECK (managed_by_client IS NULL OR length(btrim(managed_by_client)) > 0),
  -- Only a managed project is ever retired: a user deletes their own.
  ADD CONSTRAINT project_retired_is_managed
    CHECK (retired_at IS NULL OR managed_by_client IS NOT NULL);

CREATE UNIQUE INDEX project_one_live_per_client
  ON project (owner_id, managed_by_client)
  WHERE managed_by_client IS NOT NULL AND retired_at IS NULL;

-- Names are unique among the projects a user sees. A managed project's name
-- must not take one: refusing a user's name because a hidden project has it
-- would tell them the hidden project exists.
ALTER TABLE project DROP CONSTRAINT project_name_per_owner;
CREATE UNIQUE INDEX project_name_per_owner
  ON project (owner_id, name)
  WHERE managed_by_client IS NULL;

-- A managed project's sessions live in a workspace of its own, which goes
-- with the project. It has no members, and every user route reaches a
-- session only through a workspace the caller is a member of, so none
-- reaches these.
ALTER TABLE workspace DROP CONSTRAINT workspace_kind_check;
ALTER TABLE workspace
  ADD CONSTRAINT workspace_kind_check CHECK (kind IN ('user', 'common', 'managed')),
  ADD COLUMN project_id uuid UNIQUE REFERENCES project (id) ON DELETE CASCADE,
  ADD CONSTRAINT workspace_managed_project CHECK ((kind = 'managed') = (project_id IS NOT NULL));

-- That a managed workspace has no members is what keeps it hidden, so it is
-- held here rather than left to every writer of `workspace_member`.
CREATE FUNCTION refuse_managed_membership() RETURNS TRIGGER
LANGUAGE plpgsql
SET search_path = pg_catalog, public, pg_temp
AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM workspace WHERE id = NEW.workspace_id AND kind = 'managed') THEN
        RAISE EXCEPTION 'a managed workspace has no members';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER workspace_managed_no_members
BEFORE INSERT OR UPDATE ON workspace_member
FOR EACH ROW EXECUTE FUNCTION refuse_managed_membership();
