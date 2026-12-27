CREATE TABLE jobs (
  id        BIGSERIAL PRIMARY KEY,
  kind      TEXT NOT NULL,
  payload   JSONB NOT NULL DEFAULT '{}',
  status    TEXT NOT NULL DEFAULT 'queued'
            CHECK (status IN ('queued', 'running', 'done', 'failed')),
  attempts  INT NOT NULL DEFAULT 0,
  run_after TIMESTAMPTZ NOT NULL DEFAULT now(),
  locked_by TEXT
);
CREATE INDEX jobs_ready ON jobs (run_after, id) WHERE status = 'queued';

-- Tell listeners about a job the moment it commits.
CREATE FUNCTION announce_job() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  PERFORM pg_notify('jobs', NEW.id::text);
  RETURN NEW;
END $$;

CREATE TRIGGER jobs_announce AFTER INSERT ON jobs
  FOR EACH ROW EXECUTE FUNCTION announce_job();
