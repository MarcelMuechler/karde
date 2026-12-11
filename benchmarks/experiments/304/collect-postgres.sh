#!/bin/sh
# Write one PostgreSQL server stderr capture to stdout.
set -eu

image=postgres@sha256:16bc17c64a573ef34162af9298258d1aec548232985b33ed7b1eac33ba35c229
docker run --rm -i --network none --user postgres --entrypoint sh "$image" -se <<'POSTGRES'
work=$(mktemp -d)
initdb -D "$work/db" --no-locale --auth=trust >/dev/null
cat >>"$work/db/postgresql.conf" <<'CONFIG'
listen_addresses = ''
unix_socket_directories = '/tmp'
log_timezone = 'UTC'
log_line_prefix = '%m [%p] %q%u@%d '
log_connections = on
log_disconnections = on
log_checkpoints = on
log_statement = 'all'
CONFIG
pg_ctl start -D "$work/db" -l "$work/server.log" >/dev/null
export PGHOST=/tmp
psql -X -v ON_ERROR_STOP=1 -d postgres -c 'CREATE ROLE analyst LOGIN' >/dev/null
psql -X -v ON_ERROR_STOP=1 -d postgres -c 'CREATE DATABASE reports' >/dev/null
for database in postgres reports; do
    for value in 1 2 3; do
        psql -X -v ON_ERROR_STOP=1 -U analyst -d "$database" -c "SELECT $value" >/dev/null
    done
done
psql -X -v ON_ERROR_STOP=1 -d postgres -c 'CHECKPOINT' >/dev/null
pg_ctl stop -D "$work/db" -m fast >/dev/null
cat "$work/server.log"
POSTGRES
