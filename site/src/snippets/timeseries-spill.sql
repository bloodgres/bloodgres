-- On a durable database (bloodgres serve --dir ...), cap memory far below the data size.
SET shared_buffers = '256kB';
SET work_mem = '64kB';

CREATE TABLE sensors (id INT PRIMARY KEY, site TEXT NOT NULL);
INSERT INTO sensors SELECT g, 'site-' || g % 7 FROM generate_series(1, 5000) g;

INSERT INTO readings
SELECT 1 + g % 5000,
       '2026-12-02'::timestamptz + (g || ' seconds')::interval,
       15 + (g % 100) / 10.0,
       repeat('frame-' || g || '-', 40)
FROM generate_series(1, 20000) g;

-- A sort and a join that do not fit in work_mem. Both finish, on disk.
EXPLAIN ANALYZE SELECT sensor_id, at FROM readings ORDER BY raw DESC;
EXPLAIN ANALYZE SELECT s.site, r.celsius FROM readings r JOIN sensors s ON s.id = r.sensor_id;

-- Pages that did not fit in shared_buffers were read back from pages.bg.
SELECT relname, heap_blks_read, heap_blks_hit FROM pg_statio_user_tables ORDER BY relname;
