CREATE TABLE reports (id BIGSERIAL PRIMARY KEY, owner TEXT NOT NULL DEFAULT current_user, body TEXT);

-- Group privileges under a role that cannot log in, then grant it to login roles.
CREATE ROLE analysts NOLOGIN;
CREATE USER dana PASSWORD 'change-me';
GRANT analysts TO dana;
GRANT SELECT, INSERT ON reports TO analysts;
GRANT USAGE ON SEQUENCE reports_id_seq TO analysts;

-- Rows are filtered by policy, whatever the query says.
ALTER TABLE reports ENABLE ROW LEVEL SECURITY;
CREATE POLICY own_reports ON reports
  USING (owner = current_user)
  WITH CHECK (owner = current_user);

-- Inspect what you configured.
SELECT rolname, rolcanlogin FROM pg_roles WHERE rolname IN ('analysts', 'dana');
SELECT has_table_privilege('dana', 'reports', 'SELECT') AS can_read,
       has_table_privilege('dana', 'reports', 'DELETE') AS can_delete;
SELECT policyname, cmd FROM pg_policies WHERE tablename = 'reports';
