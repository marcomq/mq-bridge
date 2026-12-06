#![allow(dead_code)]
#![cfg(feature = "sqlx")]

use mq_bridge::endpoints::sqlx::{SqlxConsumer, SqlxPublisher};
use mq_bridge::test_utils::{
    PERF_TEST_MESSAGE_COUNT, add_performance_result, run_direct_perf_test,
    run_performance_pipeline_test_named, run_test_with_docker, run_test_with_docker_controller,
    setup_logging,
};
use std::sync::Arc;

const DOCKER_COMPOSE_FILE: &str = "tests/integration/docker-compose/postgres.yml";
const DATABASE_URL: &str = "postgres://testuser:testpass@localhost:5432/testdb";
const TABLE_NAME: &str = "messages";

async fn setup_db() {
    let config = mq_bridge::models::SqlxConfig {
        url: DATABASE_URL.to_string(),
        table: TABLE_NAME.to_string(),
        auto_create_table: true,
        ..Default::default()
    };
    // This will trigger table creation
    let _publisher = SqlxPublisher::new(&config).await.unwrap();
}

const CONFIG_YAML: &str = r#"
routes:
  memory_to_sqlx:
    concurrency: 4
    batch_size: 1024
    input:
      memory: { topic: "sqlx-test-in" }
    output:
      middlewares:
        - retry:
            max_attempts: 20
            initial_interval_ms: 500
            max_interval_ms: 2000
      sqlx:
        url: "postgres://testuser:testpass@localhost:5432/testdb"
        table: "messages"
        min_connections: 2

  sqlx_to_memory:
    concurrency: 4
    batch_size: 1024
    input:
      sqlx:
        url: "postgres://testuser:testpass@localhost:5432/testdb"
        table: "messages"
        delete_after_read: true
        polling_interval_ms: 20
        min_connections: 2
    output:
      memory: { topic: "sqlx-test-out", capacity: {out_capacity} }
"#;

pub async fn test_postgres_performance_pipeline() {
    setup_logging();
    run_test_with_docker(DOCKER_COMPOSE_FILE, || async {
        setup_db().await;
        let config_yaml = CONFIG_YAML.replace(
            "{out_capacity}",
            &(PERF_TEST_MESSAGE_COUNT + 1000).to_string(),
        );
        run_performance_pipeline_test_named(
            "sqlx",
            "postgres",
            &config_yaml,
            PERF_TEST_MESSAGE_COUNT,
        )
        .await;
    })
    .await;
}

pub async fn test_postgres_performance_direct() {
    setup_logging();
    run_test_with_docker(DOCKER_COMPOSE_FILE, || async {
        setup_db().await;
        let config = mq_bridge::models::SqlxConfig {
            url: DATABASE_URL.to_string(),
            table: TABLE_NAME.to_string(),
            delete_after_read: true,
            polling_interval_ms: Some(1),
            auto_create_table: true,
            ..Default::default()
        };

        let result = run_direct_perf_test(
            "SQLx (Postgres)",
            || async {
                let pub_config = config.clone();
                Arc::new(SqlxPublisher::new(&pub_config).await.unwrap())
            },
            || async {
                let consumer_config = config.clone();
                Arc::new(tokio::sync::Mutex::new(
                    SqlxConsumer::new(&consumer_config).await.unwrap(),
                ))
            },
        )
        .await;

        add_performance_result(result);
    })
    .await;
}

pub async fn test_postgres_multicolumn() {
    use mq_bridge::CanonicalMessage;
    use mq_bridge::traits::MessagePublisher;
    use sqlx::{AnyPool, Row};

    setup_logging();
    run_test_with_docker(DOCKER_COMPOSE_FILE, || async {
        sqlx::any::install_default_drivers();
        let pool = AnyPool::connect(DATABASE_URL).await.unwrap();
        sqlx::query("DROP TABLE IF EXISTS orders")
            .execute(&pool)
            .await
            .unwrap();
        // Typed columns: string-binding everything would fail on `qty INTEGER` / `price DOUBLE PRECISION`.
        sqlx::query(
            "CREATE TABLE orders (sku TEXT, qty INTEGER, price DOUBLE PRECISION, cust TEXT)",
        )
        .execute(&pool)
        .await
        .unwrap();

        let config = mq_bridge::models::SqlxConfig {
            url: DATABASE_URL.to_string(),
            table: "orders".to_string(),
            insert_query: Some(
                "INSERT INTO orders (sku, qty, price, cust) VALUES (${payload:sku}, ${payload:qty}, ${payload:price}, ${metadata:cust})"
                    .to_string(),
            ),
            ..Default::default()
        };
        let publisher = SqlxPublisher::new(&config).await.unwrap();

        let mut msg =
            CanonicalMessage::new(br#"{"sku":"abc","qty":7,"price":1.5}"#.to_vec(), None);
        msg.set_metadata("cust", "c1");
        publisher.send(msg).await.unwrap();

        // Batch of 2 with typed columns and per-row metadata.
        let mut batch = Vec::new();
        for i in 0..2 {
            let mut m = CanonicalMessage::new(
                format!(r#"{{"sku":"s{i}","qty":{},"price":{}}}"#, i * 10, i as f64 + 0.5)
                    .into_bytes(),
                None,
            );
            m.set_metadata("cust", format!("b{i}"));
            batch.push(m);
        }
        publisher.send_batch(batch).await.unwrap();

        let row = sqlx::query("SELECT sku, qty, price, cust FROM orders WHERE sku = 'abc'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let sku: String = row.get("sku");
        let qty: i32 = row.get("qty");
        let price: f64 = row.get("price");
        let cust: String = row.get("cust");
        assert_eq!(sku, "abc");
        assert_eq!(qty, 7);
        assert_eq!(price, 1.5);
        assert_eq!(cust, "c1");

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 3, "1 single + 2 batch rows expected");

        println!("[Postgres] Multi-column typed insert test successful.");
    })
    .await;
}

/// A row the table rejects fails alone, whichever way the batch is written.
pub async fn test_postgres_rejected_row_fails_alone() {
    use mq_bridge::CanonicalMessage;
    use mq_bridge::outcomes::SentBatch;
    use mq_bridge::traits::MessagePublisher;
    use sqlx::AnyPool;

    setup_logging();
    run_test_with_docker(DOCKER_COMPOSE_FILE, || async {
        sqlx::any::install_default_drivers();
        let pool = AnyPool::connect(DATABASE_URL).await.unwrap();
        let insert = "INSERT INTO rejects (k, n) VALUES (${payload:k}, ${payload:n})";
        let base = mq_bridge::models::SqlxConfig {
            url: DATABASE_URL.to_string(),
            table: "rejects".to_string(),
            ..Default::default()
        };
        let variants = [
            (
                "insert",
                mq_bridge::models::SqlxConfig {
                    insert_query: Some(insert.to_string()),
                    ..base.clone()
                },
            ),
            (
                "copy",
                mq_bridge::models::SqlxConfig {
                    insert_query: Some(insert.to_string()),
                    bulk_copy: true,
                    ..base.clone()
                },
            ),
            (
                "auto",
                mq_bridge::models::SqlxConfig {
                    columns: Some(mq_bridge::models::SqlColumns::Auto),
                    ..base.clone()
                },
            ),
            (
                "auto copy",
                mq_bridge::models::SqlxConfig {
                    columns: Some(mq_bridge::models::SqlColumns::Auto),
                    bulk_copy: true,
                    ..base.clone()
                },
            ),
        ];
        for (name, config) in variants {
            for sql in [
                "DROP TABLE IF EXISTS rejects",
                "CREATE TABLE rejects (k TEXT PRIMARY KEY, n INTEGER CHECK (n < 100))",
            ] {
                sqlx::query(sql).execute(&pool).await.unwrap();
            }
            let publisher = SqlxPublisher::new(&config).await.unwrap();
            let message = |body: &str| CanonicalMessage::new(body.as_bytes().to_vec(), None);
            let rejected = message(r#"{"k":"b","n":500}"#);
            let rejected_id = rejected.message_id;
            let sent = publisher
                .send_batch(vec![
                    message(r#"{"k":"a","n":1}"#),
                    rejected,
                    message(r#"{"k":"c","n":3}"#),
                ])
                .await
                .unwrap_or_else(|e| panic!("{name}: the whole batch failed: {e}"));
            let SentBatch::Partial { failed, .. } = sent else {
                panic!("{name}: expected one failed message");
            };
            assert_eq!(failed.len(), 1, "{name}");
            assert_eq!(failed[0].0.message_id, rejected_id, "{name}");
            let keys: Vec<String> = sqlx::query_scalar("SELECT k FROM rejects ORDER BY k")
                .fetch_all(&pool)
                .await
                .unwrap();
            assert_eq!(keys, ["a", "c"], "{name}");
        }
    })
    .await;
}

/// `columns: auto` sends one statement text with bind types that change from record to record.
pub async fn test_postgres_auto_columns_changing_bind_types() {
    use mq_bridge::CanonicalMessage;
    use mq_bridge::traits::MessagePublisher;
    use sqlx::AnyPool;

    setup_logging();
    run_test_with_docker(DOCKER_COMPOSE_FILE, || async {
        sqlx::any::install_default_drivers();
        let pool = AnyPool::connect(DATABASE_URL).await.unwrap();
        sqlx::query("DROP TABLE IF EXISTS prices")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE prices (id INTEGER PRIMARY KEY, price NUMERIC)")
            .execute(&pool)
            .await
            .unwrap();

        let config = mq_bridge::models::SqlxConfig {
            url: DATABASE_URL.to_string(),
            table: "prices".to_string(),
            columns: Some(mq_bridge::models::SqlColumns::Auto),
            max_connections: Some(1),
            ..Default::default()
        };
        let publisher = SqlxPublisher::new(&config).await.unwrap();
        for record in [
            r#"{"id":1,"price":5}"#,
            r#"{"id":2,"price":5.5}"#,
            r#"{"id":3,"price":"8.25"}"#,
        ] {
            let msg = CanonicalMessage::new(record.as_bytes().to_vec(), None);
            publisher.send(msg).await.unwrap();
        }

        let prices: Vec<String> = sqlx::query_scalar("SELECT price::text FROM prices ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(prices, ["5", "5.5", "8.25"]);
    })
    .await;
}

/// Regression: a source table with a `TIMESTAMPTZ` column (plus other types the sqlx `Any`
/// driver cannot map: `NUMERIC`, `TEXT[]`) must be readable by the cursor reader instead of
/// failing every read forever. Reads 7 columns and writes the rows to a JSON file.
pub async fn test_postgres_cursor_timestamptz_to_json() {
    use mq_bridge::traits::MessageConsumer;
    use sqlx::AnyPool;

    setup_logging();
    run_test_with_docker(DOCKER_COMPOSE_FILE, || async {
        sqlx::any::install_default_drivers();
        let pool = AnyPool::connect(DATABASE_URL).await.unwrap();
        sqlx::query("DROP TABLE IF EXISTS events")
            .execute(&pool)
            .await
            .unwrap();
        // 7 columns; created_at/amount/tags are types the `Any` driver cannot decode directly.
        sqlx::query(
            "CREATE TABLE events (\
                id BIGINT PRIMARY KEY, \
                name TEXT, \
                amount NUMERIC(10,2), \
                active BOOLEAN, \
                ratio DOUBLE PRECISION, \
                tags TEXT[], \
                created_at TIMESTAMPTZ)",
        )
        .execute(&pool)
        .await
        .unwrap();
        // Insert via literal SQL: binding NUMERIC/TIMESTAMPTZ/arrays through `Any` is itself
        // unsupported, so the values live in the statement text.
        for i in 1..=3 {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO events VALUES ({i}, 'row{i}', {i}.50, true, {i}.25, \
                 ARRAY['a','b'], TIMESTAMPTZ '2024-01-0{i} 12:00:00+00')"
            )))
            .execute(&pool)
            .await
            .unwrap();
        }

        let config = mq_bridge::models::SqlxConfig {
            url: DATABASE_URL.to_string(),
            table: "events".to_string(),
            cursor_column: Some("id".to_string()),
            cursor_id: Some("ts-json".to_string()),
            ..Default::default()
        };

        let mut reader = mq_bridge::endpoints::sqlx::SqlxCursorReader::new(&config)
            .await
            .unwrap();
        let batch = reader.receive_batch(10).await.unwrap();
        assert_eq!(batch.messages.len(), 3, "all 3 rows must be read");

        let rows: Vec<serde_json::Value> = batch
            .messages
            .iter()
            .map(|m| serde_json::from_slice(&m.payload).unwrap())
            .collect();

        // The timestamptz column must be present as a (cast-to-text) string, not null.
        let created = rows[0].get("created_at").and_then(|v| v.as_str());
        assert!(
            created.is_some_and(|s| s.starts_with("2024-01-01")),
            "created_at should be an RFC-ish string, got {:?}",
            rows[0].get("created_at")
        );
        // NUMERIC arrives as a string, TEXT[] as a JSON array; native types keep their JSON types.
        assert!(
            rows[0].get("amount").unwrap().is_string(),
            "numeric -> string"
        );
        assert_eq!(
            rows[0].get("tags"),
            Some(&serde_json::json!(["a", "b"])),
            "array -> JSON array"
        );
        assert!(rows[0].get("id").unwrap().is_i64(), "bigint stays numeric");
        assert!(
            rows[0].get("active").unwrap().is_boolean(),
            "bool stays bool"
        );

        // Write the read rows out to a JSON file, mirroring `copy --from postgres ... --to file`.
        let out_path = std::env::temp_dir().join(format!("mqb_events_{}.json", std::process::id()));
        std::fs::write(&out_path, serde_json::to_vec_pretty(&rows).unwrap()).unwrap();
        let reread: Vec<serde_json::Value> =
            serde_json::from_slice(&std::fs::read(&out_path).unwrap()).unwrap();
        assert_eq!(reread.len(), 3);
        let _ = std::fs::remove_file(&out_path);

        (batch.commit)(vec![mq_bridge::traits::MessageDisposition::Ack; 3])
            .await
            .unwrap();

        println!(
            "[Postgres] timestamptz cursor -> JSON test successful ({} rows written to file).",
            reread.len()
        );
    })
    .await;
}

/// A table larger than four ranges is read in cursor ranges on several connections while no
/// transaction is open. Rows come out in cursor order, each once, and a row whose transaction
/// is still open isn't passed: rows committed after it by newer transactions wait until it ends.
pub async fn test_postgres_cursor_range_reads() {
    use mq_bridge::endpoints::sqlx::SqlxCursorReader;
    use mq_bridge::traits::{MessageConsumer, MessageDisposition};
    use sqlx::AnyPool;

    /// Reads until `rows` holds `until` rows; a batch that's late or empty fails the test.
    async fn read_until(reader: &mut SqlxCursorReader, rows: &mut Vec<(i64, i64)>, until: usize) {
        while rows.len() < until {
            let b =
                tokio::time::timeout(std::time::Duration::from_secs(10), reader.receive_batch(5))
                    .await
                    .expect("a batch within 10 s")
                    .unwrap();
            assert!(!b.messages.is_empty(), "rows missing at {}", rows.len());
            assert!(b.messages.len() <= 5);
            rows.extend(b.messages.iter().map(|m| {
                let v: serde_json::Value = serde_json::from_slice(&m.payload).unwrap();
                (v["ts"].as_i64().unwrap(), v["id"].as_i64().unwrap())
            }));
            let n = b.messages.len();
            (b.commit)(vec![MessageDisposition::Ack; n]).await.unwrap();
        }
    }

    setup_logging();
    run_test_with_docker(DOCKER_COMPOSE_FILE, || async {
        sqlx::any::install_default_drivers();
        let pool = AnyPool::connect(DATABASE_URL).await.unwrap();
        for sql in [
            "DROP TABLE IF EXISTS ranged",
            "CREATE TABLE ranged (id INTEGER PRIMARY KEY, ts INTEGER NOT NULL)",
            "CREATE INDEX ON ranged (ts)",
            // Runs of three equal values, seven apart.
            "INSERT INTO ranged SELECT i, i / 3 * 7 FROM generate_series(0, 2999) i",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        let config = mq_bridge::models::SqlxConfig {
            url: DATABASE_URL.to_string(),
            table: "ranged".to_string(),
            cursor_column: Some("ts".to_string()),
            cursor_id: Some("ranged".to_string()),
            ..Default::default()
        };
        let mut reader = SqlxCursorReader::new(&config).await.unwrap();
        let rounds = mq_bridge::support::probe::count("sqlx.cursor.range_round");
        let mut rows = Vec::new();
        read_until(&mut reader, &mut rows, 1000).await;
        assert!(
            mq_bridge::support::probe::count("sqlx.cursor.range_round") > rounds,
            "read in ranges"
        );

        let mut open = pool.begin().await.unwrap();
        sqlx::query("INSERT INTO ranged VALUES (3000, 10000)")
            .execute(&mut *open)
            .await
            .unwrap();
        sqlx::query("INSERT INTO ranged SELECT i, i + 7000 FROM generate_series(3001, 3999) i")
            .execute(&pool)
            .await
            .unwrap();
        read_until(&mut reader, &mut rows, 3000).await;
        assert_eq!(rows.len(), 3000, "nothing past the open transaction's row");
        // The newer rows are committed, but the open row sits before them: the reader keeps
        // polling for them instead of returning.
        let held =
            tokio::time::timeout(std::time::Duration::from_secs(2), reader.receive_batch(5)).await;
        assert!(held.is_err(), "no row past the open transaction's row");
        open.commit().await.unwrap();
        read_until(&mut reader, &mut rows, 4000).await;
        assert!(
            rows.windows(2).all(|w| w[0].0 <= w[1].0),
            "cursor order kept"
        );
        let mut ids: Vec<i64> = rows.iter().map(|r| r.1).collect();
        ids.sort_unstable();
        assert_eq!(ids, (0..4000).collect::<Vec<_>>(), "every row exactly once");
    })
    .await;
}

pub async fn test_postgres_status() {
    use mq_bridge::traits::{MessageConsumer, MessagePublisher};
    use tokio::time::{Duration, sleep};

    setup_logging();
    run_test_with_docker_controller(DOCKER_COMPOSE_FILE, |controller| async move {
        setup_db().await;
        let config = mq_bridge::models::SqlxConfig {
            url: DATABASE_URL.to_string(),
            table: TABLE_NAME.to_string(),
            acquire_timeout_ms: Some(1000),
            ..Default::default()
        };

        let publisher = SqlxPublisher::new(&config).await.unwrap();
        let consumer = SqlxConsumer::new(&config).await.unwrap();

        println!("[Postgres] Checking initial status...");
        sleep(Duration::from_secs(2)).await;
        let pub_status = publisher.status().await;
        let con_status = consumer.status().await;
        assert!(
            pub_status.healthy,
            "Publisher should be healthy initially. Status: {:?}",
            pub_status
        );
        assert!(
            con_status.healthy,
            "Consumer should be healthy initially. Status: {:?}",
            con_status
        );
        println!("[Postgres] Initial status check OK.");

        controller.stop_service("postgres");
        println!("[Postgres] Service 'postgres' stopped. Waiting for disconnect detection...");

        let start = std::time::Instant::now();
        loop {
            if !publisher.status().await.healthy && !consumer.status().await.healthy {
                println!("[Postgres] Disconnect detected.");
                break;
            }
            if start.elapsed() > Duration::from_secs(20) {
                panic!("[Postgres] Timeout waiting for disconnect.");
            }
            sleep(Duration::from_secs(1)).await;
        }

        controller.start_service("postgres");
        println!("[Postgres] Service 'postgres' started. Waiting for reconnect...");

        let start = std::time::Instant::now();
        loop {
            if publisher.status().await.healthy && consumer.status().await.healthy {
                println!("[Postgres] Reconnect detected.");
                break;
            }
            if start.elapsed() > Duration::from_secs(20) {
                panic!("[Postgres] Timeout waiting for reconnect.");
            }
            sleep(Duration::from_secs(1)).await;
        }
        println!("[Postgres] Status test successful.");
    })
    .await;
}

/// A reader whose sink takes Arrow blocks sends each batch as one block, typed by the columns'
/// database types: NULL stays NULL, `numeric` stays exact as text, timestamps are microseconds
/// with infinity at the extremes. A timestamp cursor still pages, and a table with an array
/// column stays on rows.
#[cfg(feature = "parquet")]
pub async fn test_postgres_cursor_arrow_blocks() {
    use arrow_array::Array;
    use arrow_array::cast::AsArray;
    use arrow_array::types::{
        Date32Type, Float64Type, Int16Type, Int32Type, Int64Type, Time64MicrosecondType,
        TimestampMicrosecondType,
    };
    use arrow_schema::{DataType, TimeUnit};
    use mq_bridge::traits::{MessageConsumer, MessageDisposition, PackSupport};
    use sqlx::AnyPool;

    const ARROW: &str = "application/vnd.apache.arrow.stream";
    let accept_arrow = |format: &str| {
        if format == ARROW {
            PackSupport::Accept
        } else {
            PackSupport::Unsupported("test".into())
        }
    };
    let config = |table: &str, cursor: &str| mq_bridge::models::SqlxConfig {
        url: DATABASE_URL.to_string(),
        table: table.to_string(),
        cursor_column: Some(cursor.to_string()),
        ..Default::default()
    };

    setup_logging();
    run_test_with_docker(DOCKER_COMPOSE_FILE, || async {
        sqlx::any::install_default_drivers();
        let pool = AnyPool::connect(DATABASE_URL).await.unwrap();
        for sql in [
            "DROP TABLE IF EXISTS typed_rows",
            "DROP TABLE IF EXISTS typed_arrays",
            "CREATE TABLE typed_rows (id BIGINT PRIMARY KEY, small SMALLINT, n INTEGER, \
             ratio DOUBLE PRECISION, amount NUMERIC(30,10), name TEXT, flag BOOLEAN, \
             doc JSONB, raw BYTEA, ts TIMESTAMPTZ, d DATE, t TIME)",
            "INSERT INTO typed_rows VALUES \
             (1, 7, 70000, 0.5, 12345678901234567890.0123456789, 'a', true, '{\"k\": [1, 2]}', \
              '\\x0102', '2024-01-02 03:04:05.123456+00', '2024-01-02', '03:04:05.000001'), \
             (2, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, 'infinity', 'infinity', NULL), \
             (3, -1, -2, -0.25, -1, '', false, 'null', '\\x', '-infinity', '1969-12-31', '00:00')",
            "CREATE TABLE typed_arrays (id BIGINT PRIMARY KEY, tags TEXT[])",
            "INSERT INTO typed_arrays VALUES (1, ARRAY['a']), (2, NULL)",
        ] {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&pool)
                .await
                .unwrap();
        }

        // A checkpoint of this run's own, so the fresh reader below resumes from this ack only.
        let resumed = mq_bridge::models::SqlxConfig {
            cursor_id: Some(format!(
                "arrow-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            )),
            ..config("typed_rows", "id")
        };
        let mut reader = mq_bridge::endpoints::sqlx::SqlxCursorReader::new(&resumed)
            .await
            .unwrap();
        reader.offer_packed(&accept_arrow);
        let batch = reader.receive_batch(10).await.unwrap();
        assert_eq!(batch.messages.len(), 1, "one block for the batch");
        let block = &batch.messages[0];
        assert_eq!(block.get_metadata("mqb.pack.format"), Some(ARROW));
        assert_eq!(block.get_metadata("mqb.pack.count"), Some("3"));
        let mut stream =
            arrow_ipc::reader::StreamReader::try_new(&block.payload[..], None).unwrap();
        let rows = stream.next().unwrap().unwrap();
        assert!(stream.next().is_none());

        let types: Vec<_> = rows
            .schema()
            .fields()
            .iter()
            .map(|f| f.data_type().clone())
            .collect();
        assert_eq!(
            types,
            [
                DataType::Int64,
                DataType::Int16,
                DataType::Int32,
                DataType::Float64,
                DataType::Utf8,
                DataType::Utf8,
                DataType::Boolean,
                DataType::Utf8,
                DataType::Binary,
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                DataType::Date32,
                DataType::Time64(TimeUnit::Microsecond),
            ]
        );
        let doc = rows.schema().field(7).clone();
        assert_eq!(
            doc.metadata()
                .get("ARROW:extension:name")
                .map(String::as_str),
            Some("arrow.json")
        );

        let col = |name: &str| rows.column_by_name(name).unwrap().clone();
        assert_eq!(col("id").as_primitive::<Int64Type>().values(), &[1, 2, 3]);
        let small = col("small");
        let small = small.as_primitive::<Int16Type>();
        assert_eq!(
            (small.value(0), small.is_null(1), small.value(2)),
            (7, true, -1)
        );
        assert_eq!(col("n").as_primitive::<Int32Type>().value(0), 70000);
        assert_eq!(col("ratio").as_primitive::<Float64Type>().value(2), -0.25);
        let amount = col("amount");
        let amount = amount.as_string::<i32>();
        assert_eq!(amount.value(0), "12345678901234567890.0123456789");
        assert!(amount.is_null(1));
        let name = col("name");
        let name = name.as_string::<i32>();
        assert!(name.is_null(1) && name.is_valid(2) && name.value(2).is_empty());
        let docs = col("doc");
        let docs = docs.as_string::<i32>();
        assert_eq!(docs.value(0), r#"{"k": [1, 2]}"#);
        assert!(docs.is_null(1), "SQL NULL is not JSON null");
        assert_eq!(docs.value(2), "null");
        let raw = col("raw");
        let raw = raw.as_binary::<i32>();
        assert_eq!(
            (raw.value(0), raw.is_null(1), raw.value(2)),
            (&[1u8, 2][..], true, &[][..])
        );
        let ts = col("ts");
        let ts = ts.as_primitive::<TimestampMicrosecondType>();
        assert_eq!(ts.values(), &[1_704_164_645_123_456, i64::MAX, i64::MIN]);
        let d = col("d");
        let d = d.as_primitive::<Date32Type>();
        assert_eq!(d.values(), &[19_724, i32::MAX, -1]);
        let t = col("t");
        let t = t.as_primitive::<Time64MicrosecondType>();
        assert_eq!(
            (t.value(0), t.is_null(1), t.value(2)),
            (11_045_000_001, true, 0)
        );

        (batch.commit)(vec![MessageDisposition::Ack]).await.unwrap();
        drop(reader);
        let mut reader = mq_bridge::endpoints::sqlx::SqlxCursorReader::new(&resumed)
            .await
            .unwrap();
        reader.offer_packed(&accept_arrow);
        let drained = reader.receive_batch(10).await.unwrap();
        assert!(
            drained.messages.is_empty(),
            "the block's commit checkpoints past row 3"
        );

        // With source metadata, a block names its first and last row and the column of each.
        let mut reader = mq_bridge::endpoints::sqlx::SqlxCursorReader::new_with_source_metadata(
            &config("typed_rows", "id"),
            true,
        )
        .await
        .unwrap();
        reader.offer_packed(&accept_arrow);
        let batch = reader.receive_batch(10).await.unwrap();
        let block = &batch.messages[0];
        assert_eq!(block.get_metadata("mqb.src.sqlx_table"), Some("typed_rows"));
        assert_eq!(block.get_metadata("mqb.src.sqlx_cursor"), Some("1"));
        assert_eq!(block.get_metadata("mqb.src.block_end"), Some("3"));
        assert_eq!(block.get_metadata("mqb.src.block_column"), Some("id"));

        // A timestamp cursor reads its compared form from an extra column, not the block.
        let mut reader =
            mq_bridge::endpoints::sqlx::SqlxCursorReader::new(&config("typed_rows", "ts"))
                .await
                .unwrap();
        reader.offer_packed(&accept_arrow);
        let mut seen = 0;
        loop {
            let batch = reader.receive_batch(1).await.unwrap();
            if batch.messages.is_empty() {
                break;
            }
            let rows =
                arrow_ipc::reader::StreamReader::try_new(&batch.messages[0].payload[..], None)
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap();
            assert_eq!(
                rows.num_columns(),
                12,
                "the cursor column stays out of the block"
            );
            seen += rows.num_rows();
            (batch.commit)(vec![MessageDisposition::Ack]).await.unwrap();
        }
        assert_eq!(seen, 3, "every row paged once by the timestamp cursor");

        let mut reader =
            mq_bridge::endpoints::sqlx::SqlxCursorReader::new(&config("typed_arrays", "id"))
                .await
                .unwrap();
        reader.offer_packed(&accept_arrow);
        let batch = reader.receive_batch(10).await.unwrap();
        assert_eq!(
            batch.messages.len(),
            2,
            "a table with an array column stays on rows"
        );
        assert!(batch.messages[0].get_metadata("mqb.pack.format").is_none());
    })
    .await;
}

/// `bulk_copy` with `columns: auto` takes Arrow blocks: a table read as blocks copies over
/// value for value, and a row Postgres refuses fails alone, as a one-row block.
#[cfg(feature = "arrow")]
pub async fn test_postgres_arrow_blocks_copy() {
    use arrow_array::{ArrayRef, Float64Array, Int64Array, RecordBatch, StringArray};
    use mq_bridge::CanonicalMessage;
    use mq_bridge::outcomes::SentBatch;
    use mq_bridge::traits::{MessageConsumer, MessagePublisher, PublisherError};
    use sqlx::AnyPool;

    const ARROW: &str = "application/vnd.apache.arrow.stream";
    setup_logging();
    run_test_with_docker(DOCKER_COMPOSE_FILE, || async {
        sqlx::any::install_default_drivers();
        let pool = AnyPool::connect(DATABASE_URL).await.unwrap();
        for sql in [
            "DROP TABLE IF EXISTS arrow_src",
            "DROP TABLE IF EXISTS arrow_dst",
            "DROP TABLE IF EXISTS arrow_refused",
            "CREATE TABLE arrow_src (id BIGINT PRIMARY KEY, small SMALLINT, n INTEGER, \
             ratio DOUBLE PRECISION, amount NUMERIC(30,10), name TEXT, flag BOOLEAN, \
             doc JSONB, raw BYTEA, ts TIMESTAMPTZ, d DATE, t TIME, local TIMESTAMP)",
            "INSERT INTO arrow_src VALUES \
             (1, 7, 70000, 0.1, 12345678901234567890.0123456789, E'a\\tb\\nc\\\\d', true, \
              '{\"k\": [1, 2]}', '\\x0102', '2024-01-02 03:04:05.123456+00', '2024-01-02', \
              '03:04:05.000001', '2024-01-02 03:04:05.5'), \
             (2, NULL, NULL, 'NaN', NULL, NULL, NULL, NULL, NULL, 'infinity', 'infinity', NULL, NULL), \
             (3, -1, -2, '-Infinity', -1, '', false, 'null', '\\x', '-infinity', '1969-12-31', \
              '00:00', '1960-06-30 23:59:59.999999')",
            "CREATE TABLE arrow_dst (LIKE arrow_src)",
            "CREATE TABLE arrow_refused (id BIGINT PRIMARY KEY, ratio DOUBLE PRECISION, d DATE)",
        ] {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&pool)
                .await
                .unwrap();
        }
        let sink = |table: &str, bulk_copy: bool| mq_bridge::models::SqlxConfig {
            url: DATABASE_URL.to_string(),
            table: table.to_string(),
            columns: Some(mq_bridge::models::SqlColumns::Auto),
            bulk_copy,
            ..Default::default()
        };
        let rows_only = SqlxPublisher::new(&sink("arrow_dst", false)).await.unwrap();
        assert!(!rows_only.accepts_packed(ARROW).is_accept());
        let publisher = SqlxPublisher::new(&sink("arrow_dst", true)).await.unwrap();
        assert!(publisher.accepts_packed(ARROW).is_accept());

        let mut reader = mq_bridge::endpoints::sqlx::SqlxCursorReader::new(
            &mq_bridge::models::SqlxConfig {
                url: DATABASE_URL.to_string(),
                table: "arrow_src".to_string(),
                cursor_column: Some("id".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        reader.offer_packed(&|format: &str| publisher.accepts_packed(format));
        let batch = reader.receive_batch(10).await.unwrap();
        assert_eq!(batch.messages[0].get_metadata("mqb.pack.format"), Some(ARROW));
        let sent = publisher.send_batch(batch.messages).await.unwrap();
        assert!(matches!(sent, SentBatch::Ack));
        let text = |table: &str| {
            let sql = format!("SELECT string_agg(r::text, E'\\n' ORDER BY id) FROM {table} r");
            let pool = pool.clone();
            async move {
                let text: String = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                text
            }
        };
        assert_eq!(text("arrow_dst").await, text("arrow_src").await);

        let block = |ids: &[i64], day: &dyn Fn(i64) -> String| {
            let columns: Vec<ArrayRef> = vec![
                Arc::new(Int64Array::from(ids.to_vec())),
                Arc::new(Float64Array::from_iter_values(
                    ids.iter().map(|&id| id as f64 * 0.1),
                )),
                Arc::new(StringArray::from_iter_values(ids.iter().map(|&id| day(id)))),
                Arc::new(StringArray::from_iter_values(ids.iter().map(|_| "x"))),
            ];
            let names = ["id", "Ratio", "d", "not_a_column"];
            let batch = RecordBatch::try_from_iter(names.into_iter().zip(columns)).unwrap();
            let mut writer =
                arrow_ipc::writer::StreamWriter::try_new(Vec::new(), &batch.schema()).unwrap();
            writer.write(&batch).unwrap();
            writer.finish().unwrap();
            let mut message = CanonicalMessage::new(writer.into_inner().unwrap(), None);
            message.set_metadata("mqb.pack.format", ARROW);
            message.set_metadata("mqb.pack.count", ids.len().to_string());
            message
        };
        let day = |id: i64| match id {
            13 => "not a date".to_string(),
            _ => format!("2026-01-{id:02}"),
        };
        let publisher = SqlxPublisher::new(&sink("arrow_refused", true)).await.unwrap();
        let second = block(&(11..=20).collect::<Vec<_>>(), &day);
        let second_id = second.message_id;
        let sent = (publisher.send_batch(vec![block(&(1..=10).collect::<Vec<_>>(), &day), second]))
            .await
            .unwrap();
        let SentBatch::Partial { failed, .. } = sent else {
            panic!("the refused row must fail");
        };
        assert_eq!(failed.len(), 1, "only the refused row fails");
        assert!(matches!(failed[0].1, PublisherError::NonRetryable(_)));
        assert_eq!(failed[0].0.message_id, second_id);
        assert_eq!(failed[0].0.get_metadata("mqb.pack.count"), Some("1"));
        let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM arrow_refused ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(ids, (1..=20).filter(|&id| id != 13).collect::<Vec<_>>());
        let inexact: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM arrow_refused WHERE ratio <> id::float8 * 0.1::float8",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(inexact, 0, "floats copy over exactly");
    })
    .await;
}
