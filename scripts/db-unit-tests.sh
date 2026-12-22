#!/usr/bin/env bash
# Runs the ignored unit tests that need a database, one container at a time, and removes it afterwards.
#
#   scripts/db-unit-tests.sh                   every database
#   scripts/db-unit-tests.sh postgres mysql    only these
set -u
cd "$(dirname "$0")/.." || exit 1

ALL="postgres mysql mariadb mongodb"
for db in "$@"; do
  case " $ALL " in
    *" $db "*) ;;
    *) echo "unknown database: $db (one of: $ALL)" >&2; exit 2 ;;
  esac
done

current_file=""
clean_up() {
  [ -n "$current_file" ] && docker compose -f "$current_file" down -v >/dev/null 2>&1
  current_file=""
}
trap clean_up EXIT
trap 'exit 130' INT TERM

login="testuser:testpass@localhost"
shared_store="a_live_store_is_shared_and_survives_a_restart"

run() {
  local db=$1 filters
  unset MQB_SQL_TEST_URL MQB_PG_TEST_URL MQB_AGG_STORE_URL
  case "$db" in
    postgres)
      export MQB_SQL_TEST_URL="postgres://$login:5432/testdb"
      export MQB_PG_TEST_URL=$MQB_SQL_TEST_URL MQB_AGG_STORE_URL="$MQB_SQL_TEST_URL/agg_test"
      filters="endpoints::sqlx $shared_store" ;;
    mysql) export MQB_SQL_TEST_URL="mysql://$login:3306/testdb"; filters=server_row_locked ;;
    mariadb) export MQB_SQL_TEST_URL="mysql://$login:3307/testdb"; filters=server_row_locked ;;
    mongodb)
      export MQB_AGG_STORE_URL="mongodb://localhost:27017/testdb/agg_test"
      filters="endpoints::mongodb $shared_store" ;;
  esac

  current_file="tests/integration/docker-compose/$db.yml"
  docker compose -f "$current_file" up -d --wait --quiet-pull || return 1
  # One thread: the MongoDB tests share a client that is bound to one test's Tokio runtime.
  local output code
  # shellcheck disable=SC2086
  output=$(cargo test --lib --features full -- --ignored --test-threads=1 $filters 2>&1)
  code=$?
  echo "$output" | grep -vE '^ +Compiling '
  [ "$code" -eq 0 ] || return 1
  # A renamed test would match nothing and still succeed.
  echo "$output" | grep -qE 'test result: ok\. [1-9][0-9]* passed' || { echo "no test ran" >&2; return 1; }
}

failed=""
for db in ${@:-$ALL}; do
  echo "== $db"
  run "$db" || failed="$failed $db"
  clean_up
done
[ -z "$failed" ] || { echo "failed:$failed" >&2; exit 1; }
