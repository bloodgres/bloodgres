# An in-memory database named "app". Nothing is written to disk.
bloodgres serve --memory --db app --ready-file /tmp/bg.env &
while [ ! -s /tmp/bg.env ]; do sleep 0.05; done

export DATABASE_URL="$(sed -n 's/^DATABASE_URL=//p' /tmp/bg.env)"

psql "$DATABASE_URL" <<'SQL'
CREATE TABLE notes (id BIGSERIAL PRIMARY KEY, body TEXT NOT NULL);
INSERT INTO notes (body) VALUES ('hello from Bloodgres');
SELECT * FROM notes;
SQL

# Stop it with SIGTERM or SIGINT, never SIGKILL.
kill -TERM %1
