CREATE TABLE readings (
  sensor_id INT NOT NULL,
  at        TIMESTAMPTZ NOT NULL,
  celsius   NUMERIC(5, 2) NOT NULL,
  raw       TEXT
) PARTITION BY RANGE (at);

CREATE TABLE readings_2026_11 PARTITION OF readings
  FOR VALUES FROM ('2026-11-01') TO ('2026-12-01');
CREATE TABLE readings_2026_12 PARTITION OF readings
  FOR VALUES FROM ('2026-12-01') TO ('2027-01-01');
CREATE INDEX readings_2026_12_sensor ON readings_2026_12 (sensor_id, at);

-- Bulk load over the wire. Rows are routed to the right partition.
COPY readings (sensor_id, at, celsius, raw) FROM STDIN WITH (DELIMITER ',');
1,2026-11-30 23:59:00+00,18.40,ok
1,2026-12-01 00:00:00+00,18.35,ok
2,2026-12-01 00:00:00+00,21.10,ok
2,2026-12-01 00:01:00+00,21.12,ok
\.

-- The planner prunes partitions that cannot match: only December is scanned.
EXPLAIN SELECT sensor_id, avg(celsius)
FROM readings
WHERE at >= '2026-12-01' AND at < '2026-12-02'
GROUP BY sensor_id;
--  Aggregate
--    ->  Append
--          ->  Seq Scan on readings_2026_12
