# Prisma Client talks to `bloodgres serve` over loopback TCP like any PostgreSQL server.
mkdir -p .bloodgres
bloodgres serve --dir .bloodgres/dev --db app --ready-file .bloodgres/ready.env &
while [ ! -s .bloodgres/ready.env ]; do sleep 0.05; done

export DATABASE_URL="$(sed -n 's/^TCP_URL=//p' .bloodgres/ready.env)"
npx prisma generate

# `prisma migrate deploy` and `db push` do not work yet. Print the SQL and apply it with psql.
npx prisma migrate diff --from-empty --to-schema-datamodel prisma/schema.prisma --script > schema.sql
psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f schema.sql
