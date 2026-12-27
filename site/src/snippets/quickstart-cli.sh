# Start an in-memory server. It writes its connection URLs to the ready file.
bloodgres serve --memory --db app --ready-file /tmp/bg.env &
while [ ! -s /tmp/bg.env ]; do sleep 0.05; done

# Connect with anything that speaks PostgreSQL.
export DATABASE_URL="$(sed -n 's/^DATABASE_URL=//p' /tmp/bg.env)"
psql "$DATABASE_URL" -c "SELECT version()"
#  PostgreSQL 16.0 (Bloodgres 0.1.0)
