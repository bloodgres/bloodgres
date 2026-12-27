CREATE TABLE hourly (
  sensor_id INT NOT NULL,
  hour      TIMESTAMPTZ NOT NULL,
  samples   INT NOT NULL,
  avg_c     NUMERIC(5, 2) NOT NULL,
  PRIMARY KEY (sensor_id, hour)
);

-- Roll raw rows up into the hourly table: update what exists, insert what does not.
MERGE INTO hourly h
USING (
  SELECT sensor_id, date_trunc('hour', at) AS hour,
         count(*)::int AS samples, round(avg(celsius), 2) AS avg_c
  FROM readings
  GROUP BY sensor_id, date_trunc('hour', at)
) r
ON h.sensor_id = r.sensor_id AND h.hour = r.hour
WHEN MATCHED THEN
  UPDATE SET samples = r.samples, avg_c = r.avg_c
WHEN NOT MATCHED THEN
  INSERT (sensor_id, hour, samples, avg_c)
  VALUES (r.sensor_id, r.hour, r.samples, r.avg_c);
--  MERGE 3

-- Export it again.
COPY hourly TO STDOUT WITH (FORMAT csv, HEADER);
--  sensor_id,hour,samples,avg_c
--  1,2026-11-30 23:00:00+00,1,18.40
--  1,2026-12-01 00:00:00+00,1,18.35
--  2,2026-12-01 00:00:00+00,2,21.11
