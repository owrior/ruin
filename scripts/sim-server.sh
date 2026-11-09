#!/usr/bin/env bash
# Runs ruin-sim against a Postgres or MySQL server in Docker: each seed gets its own database.
#
#   scripts/sim-server.sh postgres 17 -- loop --runs 200
#   scripts/sim-server.sh mysql 8.4 -- run 42 --verbose
#   scripts/sim-server.sh postgres 18 -- smoke
#
# Seeds that fail keep their database; the container is removed on exit, so pass
# `--keep` (before `--`) to leave it running for inspection.
set -euo pipefail

engine="${1:?postgres or mysql}"
version="${2:?server version}"
shift 2
keep=""
if [[ "${1:-}" == "--keep" ]]; then keep=1; shift; fi
[[ "${1:-}" == "--" ]] && shift

cargo build -q --release -p ruin-sim

cid=""
cleanup() { [[ -z "$keep" && -n "$cid" ]] && docker stop "$cid" >/dev/null 2>&1 || true; }
trap cleanup EXIT

case "$engine" in
  postgres)
    cid=$(docker run -d --rm -e POSTGRES_PASSWORD=postgres -p 127.0.0.1::5432 "postgres:$version" \
      -c max_connections=200)
    port=$(docker port "$cid" 5432/tcp | head -n1 | sed 's/.*://')
    for _ in $(seq 1 120); do
      docker exec "$cid" pg_isready -h 127.0.0.1 -U postgres -q && break
      sleep 0.5
    done
    url="postgres://postgres:postgres@127.0.0.1:$port/postgres?sslmode=disable"
    ;;
  mysql)
    cid=$(docker run -d --rm -e MYSQL_ROOT_PASSWORD=ruin -p 127.0.0.1::3306 "mysql:$version" \
      --max-connections=300)
    port=$(docker port "$cid" 3306/tcp | head -n1 | sed 's/.*://')
    for _ in $(seq 1 180); do
      docker exec "$cid" mysql -uroot -pruin -h 127.0.0.1 -e 'SELECT 1' >/dev/null 2>&1 && break
      sleep 1
    done
    url="mysql://root:ruin@127.0.0.1:$port/mysql?danger_accept_invalid_certs=true"
    ;;
  *) echo "engine must be postgres or mysql" >&2; exit 2 ;;
esac

echo "==> $engine:$version (container ${cid:0:12})"
[[ -n "$keep" ]] && echo "    RUIN_SIM_URL=$url"
RUIN_SIM_URL="$url" target/release/ruin-sim "$@"
