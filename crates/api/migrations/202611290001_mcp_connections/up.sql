-- MCP connections: a remote MCP server whose tools a session's runs get.
--
-- A connection belongs to one session (`scope = 'session'`), and to the
-- sessions that session's agents spawn, or to every session of a project
-- (`scope = 'project'`). `origin` says who supplied it: an app through the
-- external API, or the user.
--
-- The token is encrypted under the master key, bound to the row's id. The
-- tools are the server's last answer to `tools/list`: what a run offers when
-- the server cannot be reached at run start, each call then answering that
-- the tool is unavailable.
CREATE TABLE mcp_connection (
  id uuid PRIMARY KEY,
  scope text NOT NULL CHECK (scope IN ('session', 'project')),
  session_id uuid REFERENCES session (id) ON DELETE CASCADE,
  project_id uuid REFERENCES project (id) ON DELETE CASCADE,
  origin text NOT NULL CHECK (origin IN ('external', 'user')),
  url text NOT NULL CHECK (length(url) BETWEEN 1 AND 2048),
  token_ciphertext bytea,
  token_nonce bytea,
  tools jsonb,
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now(),
  CONSTRAINT mcp_connection_scope_owner CHECK (
    (scope = 'session' AND session_id IS NOT NULL AND project_id IS NULL)
    OR (scope = 'project' AND project_id IS NOT NULL AND session_id IS NULL)
  ),
  CONSTRAINT mcp_connection_token_whole CHECK (
    (token_ciphertext IS NULL) = (token_nonce IS NULL)
  )
);

CREATE INDEX mcp_connection_session ON mcp_connection (session_id) WHERE session_id IS NOT NULL;
CREATE INDEX mcp_connection_project ON mcp_connection (project_id) WHERE project_id IS NOT NULL;

-- An app supplies one connection per session; supplying another replaces it.
CREATE UNIQUE INDEX mcp_connection_one_external_per_session
  ON mcp_connection (session_id)
  WHERE origin = 'external' AND scope = 'session';
