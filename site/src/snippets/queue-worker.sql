LISTEN jobs;

-- Producer: the job is enqueued in the same transaction as the business write.
-- If the transaction rolls back, the job never existed and nobody is notified.
BEGIN;
INSERT INTO jobs (kind, payload) VALUES
  ('send_invoice', '{"invoice_id": 42}'),
  ('send_invoice', '{"invoice_id": 43}'),
  ('reindex',      '{"table": "articles"}');
COMMIT;
--  Asynchronous notification "jobs" with payload "1" received from server process ...

-- Worker: claim one job. Rows locked by other workers are skipped, not waited for.
BEGIN;
UPDATE jobs
   SET status = 'running', attempts = attempts + 1, locked_by = 'worker-1'
 WHERE id = (
   SELECT id FROM jobs
    WHERE status = 'queued' AND run_after <= now()
    ORDER BY run_after, id
      FOR UPDATE SKIP LOCKED
    LIMIT 1
 )
RETURNING id, kind, payload;
--  1 | send_invoice | {"invoice_id": 42}

-- ... do the work, then record the outcome in the same transaction ...
UPDATE jobs SET status = 'done', locked_by = NULL WHERE id = 1;
COMMIT;
