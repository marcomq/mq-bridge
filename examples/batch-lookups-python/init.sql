CREATE TABLE customers (id bigint PRIMARY KEY, name text NOT NULL, tier text NOT NULL);
INSERT INTO customers VALUES (1, 'Ada', 'gold'), (2, 'Grace', 'silver'), (3, 'Linus', 'bronze');

CREATE TABLE orders (id bigint PRIMARY KEY, customer_id bigint NOT NULL);
INSERT INTO orders VALUES (1, 1), (2, 2), (3, 1), (4, 3), (5, 9);  -- customer 9 does not exist
