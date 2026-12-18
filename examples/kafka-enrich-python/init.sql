CREATE TABLE customers (id bigint PRIMARY KEY, name text NOT NULL, tier text NOT NULL);
INSERT INTO customers VALUES (1, 'Ada', 'gold'), (2, 'Grace', 'silver');

CREATE TABLE orders_enriched (
  order_id    bigint PRIMARY KEY,
  customer_id bigint NOT NULL,
  amount      float8 NOT NULL,
  customer    jsonb
);
