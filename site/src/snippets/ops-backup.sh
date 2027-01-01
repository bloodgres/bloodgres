# Online: PostgreSQL 16 and 18 pg_dump and pg_restore (verified live against 18.7) work against a running server.
DATABASE_URL="$(sed -n 's/^DATABASE_URL=//p' /tmp/bg.env)"
pg_dump --format=custom --file=app.dump "$DATABASE_URL"
pg_restore --exit-on-error --no-owner --dbname="${DATABASE_URL/\/app?//app_copy?}" app.dump

# Offline: stop the server that owns the directory, then snapshot every database and role.
bloodgres snapshot --dir ./data/bloodgres --out backup.bgimg
bloodgres verify backup.bgimg                     # CRC32C and format check
bloodgres restore --in backup.bgimg --dir ./data/restored

# Point in time: archive the log from now on, and replay it onto the snapshot when you need to.
bloodgres serve --dir ./data/bloodgres --db app --archive-dir ./data/archive --ready-file /tmp/bg.env
# ... work goes on, then a mistake happens: stop the server with Ctrl+C ...
bloodgres restore --in backup.bgimg --wal-archive ./data/archive \
  --pitr-time 2026-12-27T16:01:20Z --dir ./data/recovered
