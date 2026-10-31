#!/usr/bin/env bash
# Runs the live Postgres test suite against one or more server versions in Docker.
#
#   scripts/test-postgres.sh            # 14 15 16 17 18
#   scripts/test-postgres.sh 16 18      # just these
#
# Extra cargo test arguments can follow `--`: scripts/test-postgres.sh 17 -- widen_types
set -euo pipefail

versions=()
while [[ $# -gt 0 && "$1" != "--" ]]; do
  versions+=("$1")
  shift
done
[[ "${1:-}" == "--" ]] && shift
[[ ${#versions[@]} -eq 0 ]] && versions=(14 15 16 17 18)

cid=""
cleanup() { [[ -n "$cid" ]] && docker stop "$cid" >/dev/null 2>&1 || true; }
trap cleanup EXIT

for v in "${versions[@]}"; do
  echo "==> postgres:$v"
  cid=$(docker run -d --rm -e POSTGRES_PASSWORD=postgres -p 127.0.0.1::5432 "postgres:$v")
  port=$(docker port "$cid" 5432/tcp | head -n1 | sed 's/.*://')

  # The image's init phase serves only the unix socket; TCP answers once the real server is up.
  for _ in $(seq 1 120); do
    docker exec "$cid" pg_isready -h 127.0.0.1 -U postgres -q && break
    sleep 0.5
  done

  RUIN_PG_URL="postgres://postgres:postgres@127.0.0.1:$port/postgres" \
    cargo test -q -p ruin-postgres --test live -- --include-ignored "$@"

  docker stop "$cid" >/dev/null
  cid=""
done
