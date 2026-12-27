# Linux only (memory is read from /proc). Needs initdb, pg_ctl and postgres on PATH,
# with the pgvector extension installed.
git clone https://github.com/luisfelipeluis49/bloodgres.git && cd bloodgres
./scripts/build-native.sh

# Starts a private PostgreSQL cluster with fsync=on, runs every workload against all
# three engines with the same SQL, data and client, prints the table, and cleans up.
cargo run --release --example bench_vs_pg16
