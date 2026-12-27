-- Memory for cached pages, for the whole engine. Tables that do not fit stay in pages.bg
-- and are read on demand through the buffer pool. Default: 32MB.
SET shared_buffers = '64MB';

-- Memory one sort or hash join may use before it spills to disk. Per session.
SET work_mem = '8MB';

-- Rows larger than this get their big values LZ4-compressed, then moved out of line
-- into toast.bg. Per session. Default: 2048 bytes.
SET toast_tuple_target = 2048;

-- Guard rails: wall-clock limits, reported as SQLSTATE 57014 and 55P03.
SET statement_timeout = '5s';
SET lock_timeout = '2s';

-- Reclaim dead row versions and refresh planner statistics. Autovacuum is on by default.
VACUUM ANALYZE reports;
VACUUM FULL reports;   -- rewrites the table; cannot run inside a transaction block
CHECKPOINT;            -- fold the WAL into the data files now

-- What is the buffer pool doing?
SELECT relname, heap_blks_read, heap_blks_hit FROM pg_statio_user_tables;
