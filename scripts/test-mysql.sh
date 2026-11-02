#!/usr/bin/env bash
# Runs the live MySQL test suite against one or more server versions in Docker.
#
#   scripts/test-mysql.sh            # 8.0 8.4
#   scripts/test-mysql.sh 8.4        # just this
#
# Extra cargo test arguments can follow `--`: scripts/test-mysql.sh 8.4 -- views
set -euo pipefail

versions=()
while [[ $# -gt 0 && "$1" != "--" ]]; do
  versions+=("$1")
  shift
done
[[ "${1:-}" == "--" ]] && shift
[[ ${#versions[@]} -eq 0 ]] && versions=(8.0 8.4)

# The suites run `ruin` end to end too (e.g. `ruin init --from-db`).
cargo build -q -p ruin-cli

cid=""
cleanup() { [[ -n "$cid" ]] && docker stop "$cid" >/dev/null 2>&1 || true; }
trap cleanup EXIT

for v in "${versions[@]}"; do
  echo "==> mysql:$v"
  cid=$(docker run -d --rm -e MYSQL_ROOT_PASSWORD=mysql -p 127.0.0.1::3306 "mysql:$v")
  port=$(docker port "$cid" 3306/tcp | head -n1 | sed 's/.*://')

  # The image's init phase runs without networking; TCP answers once the real server is up.
  for _ in $(seq 1 240); do
    docker exec "$cid" mysqladmin ping -h 127.0.0.1 -uroot -pmysql --silent >/dev/null 2>&1 && break
    sleep 0.5
  done

  # The image generates a self-signed certificate; TLS also satisfies MySQL 8's default auth.
  RUIN_MYSQL_URL="mysql://root:mysql@127.0.0.1:$port/mysql?danger_accept_invalid_certs=true" \
    cargo test -q -p ruin-mysql --test live -- --include-ignored "$@"

  docker stop "$cid" >/dev/null
  cid=""
done
