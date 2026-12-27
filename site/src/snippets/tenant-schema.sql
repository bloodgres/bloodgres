-- 1. One login role per tenant, grouped under a role that cannot log in.
CREATE ROLE tenant_users NOLOGIN;
CREATE USER acme   PASSWORD 'acme-secret';
CREATE USER globex PASSWORD 'globex-secret';
GRANT tenant_users TO acme, globex;

-- 2. One shared table. Every row records which tenant owns it.
CREATE TABLE invoices (
  id       BIGSERIAL PRIMARY KEY,
  tenant   TEXT NOT NULL DEFAULT current_user,
  customer TEXT NOT NULL,
  amount   NUMERIC(12, 2) NOT NULL CHECK (amount >= 0),
  locked   BOOLEAN NOT NULL DEFAULT false
);
GRANT SELECT, INSERT, UPDATE, DELETE ON invoices TO tenant_users;
GRANT USAGE ON SEQUENCE invoices_id_seq TO tenant_users;

-- 3. Turn row-level security on. FORCE applies it to the table owner as well.
ALTER TABLE invoices ENABLE ROW LEVEL SECURITY;
ALTER TABLE invoices FORCE ROW LEVEL SECURITY;

-- Permissive: a tenant reads and writes only its own rows.
CREATE POLICY tenant_isolation ON invoices
  USING (tenant = current_user)
  WITH CHECK (tenant = current_user);

-- Restrictive: on top of that, a locked invoice can no longer be changed.
CREATE POLICY frozen_when_locked ON invoices AS RESTRICTIVE
  FOR UPDATE
  USING (NOT locked)
  WITH CHECK (true);

-- 4. One deliberate way around the policies: this runs with its owner's rights.
CREATE FUNCTION platform_revenue() RETURNS NUMERIC
  LANGUAGE sql SECURITY DEFINER
  AS $$ SELECT coalesce(sum(amount), 0) FROM invoices $$;
REVOKE ALL ON FUNCTION platform_revenue() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION platform_revenue() TO acme;
