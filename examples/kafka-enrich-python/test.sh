#!/usr/bin/env bash
# Smoke test run by CI: sends orders, runs the route, checks the table and the dead-letter topic.
# Needs Docker and a Python with python/requirements.txt installed.
set -euo pipefail
cd "$(dirname "$0")"
PYTHON=${PYTHON:-python3}

sql() { docker compose exec -T postgres psql -U app -d app -tAc "$1"; }
expect() { # expect <description> <query> <expected>
  local got; got=$(sql "$2")
  if [ "$got" = "$3" ]; then echo "ok: $1"; return; fi
  echo "FAILED: $1"; echo "  expected: $3"; echo "  got:      $got"; exit 1
}

route=""
trap '[ -n "$route" ] && kill "$route" 2>/dev/null && wait "$route" 2>/dev/null || true; docker compose down -v >/dev/null 2>&1' EXIT
docker compose up -d --wait

"$PYTHON" python/send_orders.py
"$PYTHON" python/enrich.py & route=$!

for _ in $(seq 1 60); do
  [ "$(sql 'SELECT count(*) FROM orders_enriched')" = "3" ] && break
  sleep 1
done

expect "valid orders are written once, the repeated one included" \
  "SELECT string_agg(order_id::text, ',' ORDER BY order_id) FROM orders_enriched" "1,2,3"
expect "orders carry the customer from Postgres" \
  "SELECT customer->>'name' || '/' || (customer->>'tier') FROM orders_enriched WHERE order_id = 1" "Ada/gold"
expect "an unknown customer is stored without customer data" \
  "SELECT coalesce(customer::text, 'null') FROM orders_enriched WHERE order_id = 3" "null"

failed=$(docker compose exec -T kafka kafka-console-consumer --bootstrap-server localhost:9092 \
  --topic orders.failed --from-beginning --max-messages 2 --timeout-ms 30000 2>/dev/null || true)
for id in 4 5; do
  case "$failed" in
    *"\"order_id\": $id"* | *"\"order_id\":$id"*) echo "ok: order $id is in orders.failed" ;;
    *) echo "FAILED: order $id is not in orders.failed: $failed"; exit 1 ;;
  esac
done
