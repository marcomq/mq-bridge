#!/usr/bin/env bash
# Smoke test run by CI: starts the app, asks REST and GraphQL, checks the answers.
# Needs Docker and a Python with requirements.txt installed.
set -euo pipefail
cd "$(dirname "$0")"
PYTHON=${PYTHON:-python3}

app=""
trap '[ -n "$app" ] && kill "$app" 2>/dev/null && wait "$app" 2>/dev/null || true; docker compose down -v >/dev/null 2>&1' EXIT
docker compose up -d --wait
"$PYTHON" -m uvicorn app:app --port 8000 --log-level warning & app=$!

get() { curl -sS --retry 30 --retry-delay 1 --retry-all-errors -o /dev/null -w '%{http_code}' "http://127.0.0.1:8000$1"; }
expect() { # expect <description> <got> <expected>
  if [ "$2" = "$3" ]; then echo "ok: $1"; return; fi
  echo "FAILED: $1"; echo "  expected: $3"; echo "  got:      $2"; exit 1
}

get /customers/1 >/dev/null 2>&1
expect "a customer by id" "$(curl -sS http://127.0.0.1:8000/customers/1)" '{"id":1,"name":"Ada","tier":"gold"}'
expect "an unknown customer is a 404" "$(get /customers/99)" "404"

queries() { docker compose logs postgres 2>/dev/null | grep -c 'execute.*FROM customers' || true; }
before=$(queries)
query='{"query": "{ orders { id customer { name } } }"}'
expect "every order gets its customer, an unknown one null" \
  "$(curl -sS http://127.0.0.1:8000/graphql -H 'Content-Type: application/json' -d "$query")" \
  '{"data":{"orders":[{"id":1,"customer":{"name":"Ada"}},{"id":2,"customer":{"name":"Grace"}},{"id":3,"customer":{"name":"Ada"}},{"id":4,"customer":{"name":"Linus"}},{"id":5,"customer":null}]}}'
sleep 1
# A first call can be dispatched alone before the others are queued, so allow 1 to 4.
n=$(( $(queries) - before ))
expect "the five customers of the GraphQL request share queries" \
  "$( [ "$n" -ge 1 ] && [ "$n" -lt 5 ] && echo batched || echo "$n queries")" "batched"
