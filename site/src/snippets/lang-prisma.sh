# Prisma Client talks to `bloodgres serve` over loopback TCP like any PostgreSQL server.
mkdir -p .bloodgres
bloodgres serve --dir .bloodgres/dev --db app --ready-file .bloodgres/ready.env &
while [ ! -s .bloodgres/ready.env ]; do sleep 0.05; done

export DATABASE_URL="$(sed -n 's/^TCP_URL=//p' .bloodgres/ready.env)"

# Create the tables of the schema and generate the client.
npx prisma migrate dev --name init
