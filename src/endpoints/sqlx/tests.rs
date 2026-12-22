use super::cursor::{SqlCursor, pg_rfc3339};
use super::*;
use crate::traits::{MessageConsumer, MessagePublisher};
use tempfile::tempdir;

/// Build a SQLite connection URL from a filesystem path, portably. On Windows a file URL
/// needs the three-slash form and forward slashes; elsewhere the two-slash form is fine.
fn sqlite_url(path: &std::path::Path) -> String {
    #[cfg(windows)]
    {
        format!("sqlite:///{}", path.to_string_lossy().replace('\\', "/"))
    }
    #[cfg(not(windows))]
    {
        format!("sqlite://{}", path.to_str().unwrap())
    }
}

#[test]
fn only_an_enforcing_ssl_mode_counts_as_encrypted() {
    let enforces = |url: &str| url_enforces_tls(&url::Url::parse(url).unwrap());
    assert!(enforces("postgres://db/app?sslmode=verify-full"));
    assert!(enforces("postgres://db/app?sslmode=require"));
    assert!(enforces("mysql://db/app?ssl-mode=VERIFY_IDENTITY"));
    assert!(!enforces("postgres://db/app"));
    assert!(!enforces("postgres://db/app?sslmode=prefer"));
    assert!(!enforces("mysql://db/app?ssl-mode=PREFERRED"));
    // The driver applies the last value of a repeated option.
    assert!(!enforces(
        "mysql://db/app?ssl-mode=REQUIRED&ssl-mode=PREFERRED"
    ));
    assert!(enforces("postgres://db/app?sslmode=prefer&sslmode=require"));
    // An option another driver reads does not encrypt this one.
    assert!(!enforces("postgres://db/app?encrypt=true"));
    assert!(!enforces("mysql://db/app?encrypt=strict"));
    // Keys the driver ignores neither enforce TLS nor override an earlier mode.
    assert!(!enforces("mysql://db/app?SSL-MODE=REQUIRED"));
    assert!(!enforces("postgres://db/app?ssl_mode=require"));
    assert!(enforces(
        "mysql://db/app?ssl-mode=REQUIRED&SSL-MODE=PREFERRED"
    ));
}

#[test]
fn push_copy_text_escapes_control_chars() {
    let escaped = |s| {
        let mut out = String::new();
        push_copy_text(&mut out, s);
        out
    };
    assert_eq!(escaped("plain"), "plain");
    assert_eq!(escaped("a\tb\nc\r\\d"), "a\\tb\\nc\\r\\\\d");
}

#[test]
fn extract_copy_columns_accepts_token_only_tuple() {
    let (table, cols) = extract_copy_columns(
            "INSERT INTO orders (sku, qty, cust) VALUES (${payload:sku}, ${payload:qty}, ${metadata:cust})",
            3,
        )
        .unwrap();
    assert_eq!(table, "orders");
    assert_eq!(cols, vec!["sku", "qty", "cust"]);
}

#[test]
fn extract_copy_columns_rejects_on_conflict_and_literals() {
    // ON CONFLICT is not expressible via COPY.
    assert!(
        extract_copy_columns(
            "INSERT INTO t (a) VALUES (${payload:a}) ON CONFLICT DO NOTHING",
            1,
        )
        .is_err()
    );
    // A non-token literal in the VALUES tuple breaks positional mapping. token_count matches the
    // two columns so the count check passes and the literal-residue check is what rejects it.
    assert!(extract_copy_columns("INSERT INTO t (a, b) VALUES (${payload:a}, now())", 2,).is_err());
    // Column count must match the token count.
    assert!(extract_copy_columns("INSERT INTO t (a, b) VALUES (${payload:a})", 1).is_err());
    // COPY writes one row per message; a second tuple would be dropped.
    assert!(extract_copy_columns("INSERT INTO t (a) VALUES (${payload:a}), ('audit')", 1).is_err());
    // COPY takes no alias.
    let (table, _) =
        extract_copy_columns("INSERT INTO s.t AS x (a) VALUES (${payload:a})", 1).unwrap();
    assert_eq!(table, "s.t");
}

async fn setup_db_file() -> (tempfile::TempDir, String) {
    use sqlx::Connection;
    sqlx::any::install_default_drivers();
    let dir = tempdir().unwrap();
    let path = dir.path().join("test.db");
    let url = sqlite_url(&path);

    // Explicitly create the file first and drop the handle to avoid locking issues on Windows.
    // The `connect` call will create the file if it doesn't exist, but this can be racy in tests.
    drop(tokio::fs::File::create(&path).await.unwrap());

    let mut conn = sqlx::AnyConnection::connect(&url).await.unwrap();
    sqlx::query(
        "CREATE TABLE messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                payload BLOB NOT NULL,
                locked_until DATETIME,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP
            )",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    conn.close().await.unwrap();
    (dir, url)
}

/// Creates an arbitrary (non mq-bridge) table `orders(id, sku, qty)` seeded with `n` rows.
async fn setup_arbitrary_table(n: i64) -> (tempfile::TempDir, String, AnyPool) {
    sqlx::any::install_default_drivers();
    let dir = tempdir().unwrap();
    let path = dir.path().join("arb.db");
    let url = sqlite_url(&path);
    drop(tokio::fs::File::create(&path).await.unwrap());
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE orders (id INTEGER PRIMARY KEY, sku TEXT, qty INTEGER)")
        .execute(&pool)
        .await
        .unwrap();
    for i in 1..=n {
        sqlx::query("INSERT INTO orders (id, sku, qty) VALUES (?, ?, ?)")
            .bind(i)
            .bind(format!("sku{}", i))
            .bind(i * 10)
            .execute(&pool)
            .await
            .unwrap();
    }
    (dir, url, pool)
}

#[test]
fn test_sql_cursor_encode_decode_roundtrip() {
    for c in [SqlCursor::Int(42), SqlCursor::Text("abc:def".into())] {
        assert_eq!(SqlCursor::decode(&c.encode()), Some(c));
    }
    assert_eq!(SqlCursor::decode("garbage"), None);
}

// Regression: a non-unique cursor_column must not lose rows that share the value at a
// page boundary. `ts` has a duplicate (20) straddling a batch of 2; all 5 rows must be
// emitted exactly once. The naive `col > last` + LIMIT would drop the second ts=20.
#[tokio::test]
async fn test_sqlx_cursor_reader_non_unique_column_no_loss() {
    sqlx::any::install_default_drivers();
    let dir = tempdir().unwrap();
    let path = dir.path().join("dup.db");
    let url = sqlite_url(&path);
    drop(tokio::fs::File::create(&path).await.unwrap());
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE events (id INTEGER PRIMARY KEY, ts INTEGER)")
        .execute(&pool)
        .await
        .unwrap();
    for (id, ts) in [(1, 10), (2, 20), (3, 20), (4, 30), (5, 40)] {
        sqlx::query("INSERT INTO events (id, ts) VALUES (?, ?)")
            .bind(id)
            .bind(ts)
            .execute(&pool)
            .await
            .unwrap();
    }

    let config = SqlxConfig {
        url: url.clone(),
        table: "events".to_string(),
        cursor_column: Some("ts".to_string()),
        ..Default::default()
    };
    let mut reader = SqlxCursorReader::new(&config).await.unwrap();

    let mut ids = Vec::new();
    loop {
        let b = reader.receive_batch(2).await.unwrap();
        if b.messages.is_empty() {
            break;
        }
        for m in &b.messages {
            let v: serde_json::Value = serde_json::from_slice(&m.payload).unwrap();
            ids.push(v["id"].as_i64().unwrap());
        }
        let n = b.messages.len();
        (b.commit)(vec![MessageDisposition::Ack; n]).await.unwrap();
    }
    ids.sort_unstable();
    assert_eq!(
        ids,
        vec![1, 2, 3, 4, 5],
        "no row lost at the duplicate boundary"
    );
}

// A table larger than four ranges is read in cursor ranges on several connections. Gaps and
// runs of equal values must still come out in cursor order, every row once, and a nack must
// rewind the reader to the nacked row.
#[tokio::test]
async fn test_sqlx_cursor_reader_range_reads_keep_order_and_rewind_on_nack() {
    sqlx::any::install_default_drivers();
    let dir = tempdir().unwrap();
    let path = dir.path().join("ranges.db");
    let url = sqlite_url(&path);
    drop(tokio::fs::File::create(&path).await.unwrap());
    let pool = AnyPool::connect(&url).await.unwrap();
    // Runs of three equal values, seven apart. `skewed` starts at `i64::MIN` and ends far
    // away, so one range holds nearly every row and has to be cut.
    for (table, ts) in [
        ("events", "i / 3 * 7"),
        (
            "skewed",
            "CASE i WHEN 0 THEN -9223372036854775808 WHEN 1999 THEN 1 << 50 ELSE i / 3 * 7 END",
        ),
    ] {
        for sql in [
            format!("CREATE TABLE {table} (id INTEGER PRIMARY KEY, ts INTEGER)"),
            format!(
                "INSERT INTO {table} (id, ts) WITH RECURSIVE s(i) AS \
                 (SELECT 0 UNION ALL SELECT i + 1 FROM s WHERE i < 1999) SELECT i, {ts} FROM s"
            ),
        ] {
            sqlx::query(template::audited_sql(&sql))
                .execute(&pool)
                .await
                .unwrap();
        }
    }
    let config_of = |table: &str| SqlxConfig {
        url: url.clone(),
        table: table.to_string(),
        cursor_column: Some("ts".to_string()),
        ..Default::default()
    };
    let config = config_of("events");
    let read = |m: &CanonicalMessage| {
        let v: serde_json::Value = serde_json::from_slice(&m.payload).unwrap();
        (v["ts"].as_i64().unwrap(), v["id"].as_i64().unwrap())
    };

    for table in ["events", "skewed"] {
        let mut reader = SqlxCursorReader::new(&config_of(table)).await.unwrap();
        let mut rows = Vec::new();
        loop {
            let b = reader.receive_batch(5).await.unwrap();
            if b.messages.is_empty() {
                break;
            }
            assert!(b.messages.len() <= 5);
            rows.extend(b.messages.iter().map(read));
            let n = b.messages.len();
            (b.commit)(vec![MessageDisposition::Ack; n]).await.unwrap();
        }
        assert!(
            rows.windows(2).all(|w| w[0].0 <= w[1].0),
            "{table}: cursor order kept"
        );
        let mut ids: Vec<i64> = rows.iter().map(|r| r.1).collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            (0..2000).collect::<Vec<_>>(),
            "{table}: every row exactly once"
        );
    }

    let mut reader = SqlxCursorReader::new(&config).await.unwrap();
    for _ in 0..3 {
        let b = reader.receive_batch(5).await.unwrap();
        let n = b.messages.len();
        (b.commit)(vec![MessageDisposition::Ack; n]).await.unwrap();
    }
    let b = reader.receive_batch(5).await.unwrap();
    let nacked = read(&b.messages[0]).0;
    let mut dispositions = vec![MessageDisposition::Ack; b.messages.len()];
    dispositions[0] = MessageDisposition::Nack;
    (b.commit)(dispositions).await.unwrap();
    let again = reader.receive_batch(5).await.unwrap();
    assert_eq!(
        read(&again.messages[0]).0,
        nacked,
        "reads again from the nacked row"
    );
}

// Regression: an equal-value group larger than batch_size can never be paged, so the error
// must be Permanent. Classified as Connection it read as transient and the route re-polled
// the same unpageable page forever, hanging `--drain` instead of exiting.
#[tokio::test]
async fn test_sqlx_cursor_oversized_equal_group_is_permanent() {
    sqlx::any::install_default_drivers();
    let dir = tempdir().unwrap();
    let path = dir.path().join("wide.db");
    let url = sqlite_url(&path);
    drop(tokio::fs::File::create(&path).await.unwrap());
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE events (id INTEGER PRIMARY KEY, ts INTEGER)")
        .execute(&pool)
        .await
        .unwrap();
    // Four rows share ts=20, so a batch of 2 can never advance past the group.
    for (id, ts) in [(1, 20), (2, 20), (3, 20), (4, 20), (5, 30)] {
        sqlx::query("INSERT INTO events (id, ts) VALUES (?, ?)")
            .bind(id)
            .bind(ts)
            .execute(&pool)
            .await
            .unwrap();
    }

    let config = SqlxConfig {
        url: url.clone(),
        table: "events".to_string(),
        cursor_column: Some("ts".to_string()),
        ..Default::default()
    };
    let mut reader = SqlxCursorReader::new(&config).await.unwrap();

    let err = reader.receive_batch(2).await.expect_err("cannot page");
    assert!(
        matches!(err, ConsumerError::Permanent(_)),
        "expected ConsumerError::Permanent, got {err:?}"
    );
}

// Regression: a mid-batch Nack must make the nacked (and following) rows re-read by the
// same running reader, not skipped until a restart. Rows 1..4 are read; row 3 is nacked,
// so the next receive_batch on the same reader resumes at row 3.
#[tokio::test]
async fn test_sqlx_cursor_reader_nack_redelivers_in_process() {
    let (_dir, url, _pool) = setup_arbitrary_table(5).await;
    let config = SqlxConfig {
        url: url.clone(),
        table: "orders".to_string(),
        cursor_column: Some("id".to_string()),
        ..Default::default()
    };
    let mut reader = SqlxCursorReader::new(&config).await.unwrap();

    let b = reader.receive_batch(4).await.unwrap();
    assert_eq!(b.messages.len(), 4);
    (b.commit)(vec![
        MessageDisposition::Ack,
        MessageDisposition::Ack,
        MessageDisposition::Nack,
        MessageDisposition::Ack,
    ])
    .await
    .unwrap();

    // Same reader (no restart): must re-read from row 3 (the first nacked row).
    let b2 = reader.receive_batch(4).await.unwrap();
    let ids: Vec<i64> = b2
        .messages
        .iter()
        .map(|m| {
            serde_json::from_slice::<serde_json::Value>(&m.payload).unwrap()["id"]
                .as_i64()
                .unwrap()
        })
        .collect();
    assert_eq!(
        ids,
        vec![3, 4, 5],
        "nacked rows must be redelivered in-process"
    );
}

#[tokio::test]
async fn test_sqlx_cursor_reader_resumes_and_is_nondestructive() {
    let (_dir, url, pool) = setup_arbitrary_table(5).await;
    let config = SqlxConfig {
        url: url.clone(),
        table: "orders".to_string(),
        cursor_column: Some("id".to_string()),
        cursor_id: Some("copy-1".to_string()),
        ..Default::default()
    };

    let mut reader = SqlxCursorReader::new(&config).await.unwrap();
    let b1 = reader.receive_batch(3).await.unwrap();
    assert_eq!(b1.messages.len(), 3);
    // Payload is the full row serialized to JSON.
    let v: serde_json::Value = serde_json::from_slice(&b1.messages[0].payload).unwrap();
    assert_eq!(v["id"], 1);
    assert_eq!(v["sku"], "sku1");
    assert_eq!(v["qty"], 10);
    (b1.commit)(vec![MessageDisposition::Ack; 3]).await.unwrap();

    let b2 = reader.receive_batch(3).await.unwrap();
    assert_eq!(b2.messages.len(), 2);
    (b2.commit)(vec![MessageDisposition::Ack; 2]).await.unwrap();

    // Drained -> empty batch, independent of how the route handles empty batches.
    let b3 = reader.receive_batch(3).await.unwrap();
    assert!(b3.messages.is_empty());

    // Source table is untouched.
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 5);

    // Checkpoint persisted in the auto-unique default meta table, keyed by <source>:<id>.
    let last: String = sqlx::query_scalar(
        "SELECT last_value FROM mqb_cursors_orders WHERE cursor_id = 'orders:copy-1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let stored: serde_json::Value = serde_json::from_str(&last).unwrap();
    assert_eq!(stored["value"], "int:5");
    assert_eq!(stored["source"], "sqlx:orders:id");

    // Restart from a fresh reader: resumes past the checkpoint -> nothing re-emitted.
    let mut reader2 = SqlxCursorReader::new(&config).await.unwrap();
    let again = reader2.receive_batch(10).await.unwrap();
    assert!(again.messages.is_empty());
}

/// The cursor reader writes row JSON straight into the payload buffer rather than building a
/// `serde_json::Value`, so escaping, blob hex and nulls are hand-written and worth pinning.
#[tokio::test]
async fn test_sqlx_cursor_reader_json_escapes_blobs_and_nulls() {
    sqlx::any::install_default_drivers();
    let dir = tempdir().unwrap();
    let path = dir.path().join("enc.db");
    let url = sqlite_url(&path);
    drop(tokio::fs::File::create(&path).await.unwrap());
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query(
        r#"CREATE TABLE t (id INTEGER PRIMARY KEY, "he""llo" TEXT, ratio REAL, raw BLOB, maybe TEXT)"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(r#"INSERT INTO t (id, "he""llo", ratio, raw, maybe) VALUES (?, ?, ?, ?, NULL)"#)
        .bind(1i64)
        .bind("quote\" back\\slash \n tab\t ünïcode")
        .bind(0.5f64)
        .bind(vec![0x00u8, 0x0f, 0xff])
        .execute(&pool)
        .await
        .unwrap();

    let config = SqlxConfig {
        url,
        table: "t".to_string(),
        cursor_column: Some("id".to_string()),
        ..Default::default()
    };
    let mut reader = SqlxCursorReader::new(&config).await.unwrap();
    let b = reader.receive_batch(10).await.unwrap();
    assert_eq!(b.messages.len(), 1);

    // Parsing at all proves the quoted column name and control chars were escaped correctly.
    let v: serde_json::Value = serde_json::from_slice(&b.messages[0].payload).unwrap();
    assert_eq!(v["he\"llo"], "quote\" back\\slash \n tab\t ünïcode");
    assert_eq!(v["ratio"], 0.5);
    assert_eq!(v["raw"], "000fff");
    assert!(v["maybe"].is_null());
}

/// SQLite types values, not columns, so an untyped column holds a different storage class per
/// row. Reading the kind off `AnyRow`'s column (fixed for the whole result set) pinned every
/// row to the first one's type — a NULL first row silenced the column entirely and made the
/// cursor undecodable.
#[tokio::test]
async fn test_sqlx_cursor_reader_mixed_value_types_per_row() {
    sqlx::any::install_default_drivers();
    let dir = tempdir().unwrap();
    let path = dir.path().join("mixed.db");
    let url = sqlite_url(&path);
    drop(tokio::fs::File::create(&path).await.unwrap());
    let pool = AnyPool::connect(&url).await.unwrap();
    // Untyped columns: SQLite stores each value's own class rather than a column affinity.
    sqlx::query("CREATE TABLE mixed (k, val)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO mixed (k, val) VALUES (1, NULL)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO mixed (k, val) VALUES (2, 42)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO mixed (k, val) VALUES (3, 'text')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO mixed (k, val) VALUES (4, x'00ff')")
        .execute(&pool)
        .await
        .unwrap();

    let config = SqlxConfig {
        url,
        table: "mixed".to_string(),
        cursor_column: Some("k".to_string()),
        cursor_id: Some("mixed-1".to_string()),
        ..Default::default()
    };
    let mut reader = SqlxCursorReader::new(&config).await.unwrap();
    // The cursor itself decodes from an untyped column whose first row is not NULL-pinned.
    let b = reader.receive_batch(10).await.unwrap();
    assert_eq!(b.messages.len(), 4);

    let vals: Vec<serde_json::Value> = b
        .messages
        .iter()
        .map(|m| serde_json::from_slice::<serde_json::Value>(&m.payload).unwrap()["val"].clone())
        .collect();
    assert!(vals[0].is_null());
    assert_eq!(vals[1], 42);
    assert_eq!(vals[2], "text");
    assert_eq!(vals[3], "00ff");

    // The checkpoint advanced, so a restart sees nothing left.
    (b.commit)(vec![MessageDisposition::Ack; 4]).await.unwrap();
    let mut reader2 = SqlxCursorReader::new(&config).await.unwrap();
    assert!(reader2.receive_batch(10).await.unwrap().messages.is_empty());
}

/// A text cursor in an untyped column must decode as text, not be pinned to the first row.
#[tokio::test]
async fn test_sqlx_cursor_reader_untyped_text_cursor() {
    sqlx::any::install_default_drivers();
    let dir = tempdir().unwrap();
    let path = dir.path().join("untyped_text.db");
    let url = sqlite_url(&path);
    drop(tokio::fs::File::create(&path).await.unwrap());
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE t (k, payload)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO t (k, payload) VALUES ('a', 1), ('b', 2)")
        .execute(&pool)
        .await
        .unwrap();

    let config = SqlxConfig {
        url,
        table: "t".to_string(),
        cursor_column: Some("k".to_string()),
        cursor_id: Some("untyped-text-1".to_string()),
        ..Default::default()
    };
    let mut reader = SqlxCursorReader::new(&config).await.unwrap();
    let b = reader.receive_batch(10).await.unwrap();
    assert_eq!(b.messages.len(), 2);
    (b.commit)(vec![MessageDisposition::Ack; 2]).await.unwrap();

    let mut reader2 = SqlxCursorReader::new(&config).await.unwrap();
    assert!(reader2.receive_batch(10).await.unwrap().messages.is_empty());
}

#[tokio::test]
async fn test_sqlx_cursor_reader_partial_ack_resumes_at_boundary() {
    let (_dir, url, _pool) = setup_arbitrary_table(5).await;
    let config = SqlxConfig {
        url: url.clone(),
        table: "orders".to_string(),
        cursor_column: Some("id".to_string()),
        cursor_id: Some("copy-1".to_string()),
        ..Default::default()
    };

    let mut reader = SqlxCursorReader::new(&config).await.unwrap();
    let b = reader.receive_batch(4).await.unwrap();
    assert_eq!(b.messages.len(), 4);
    // Ack the first two, nack the rest: checkpoint must stop at the contiguous boundary.
    (b.commit)(vec![
        MessageDisposition::Ack,
        MessageDisposition::Ack,
        MessageDisposition::Nack,
        MessageDisposition::Nack,
    ])
    .await
    .unwrap();

    // A restart resumes at row 3 (ids 3,4,5), never skipping the nacked rows.
    let mut reader2 = SqlxCursorReader::new(&config).await.unwrap();
    let b2 = reader2.receive_batch(10).await.unwrap();
    assert_eq!(b2.messages.len(), 3);
    let first: serde_json::Value = serde_json::from_slice(&b2.messages[0].payload).unwrap();
    assert_eq!(first["id"], 3);
}

#[tokio::test]
async fn test_sqlx_cursor_reader_text_column_with_file_checkpoint() {
    sqlx::any::install_default_drivers();
    let dir = tempdir().unwrap();
    let path = dir.path().join("ev.db");
    let url = sqlite_url(&path);
    drop(tokio::fs::File::create(&path).await.unwrap());
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE events (k TEXT PRIMARY KEY, data TEXT)")
        .execute(&pool)
        .await
        .unwrap();
    for k in ["a", "b", "c"] {
        sqlx::query("INSERT INTO events (k, data) VALUES (?, ?)")
            .bind(k)
            .bind(format!("data-{}", k))
            .execute(&pool)
            .await
            .unwrap();
    }

    let ckpt = dir.path().join("cursors.json");
    // Absolute tempdir path -> `file:///abs/path` (three-slash form), portable across OSes.
    let ckpt_url = url::Url::from_file_path(&ckpt).unwrap().to_string();
    let config = SqlxConfig {
        url: url.clone(),
        table: "events".to_string(),
        cursor_column: Some("k".to_string()),
        cursor_id: Some("c1".to_string()),
        checkpoint_store: Some(ckpt_url),
        ..Default::default()
    };

    let mut reader = SqlxCursorReader::new(&config).await.unwrap();
    let b = reader.receive_batch(10).await.unwrap();
    assert_eq!(b.messages.len(), 3);
    (b.commit)(vec![MessageDisposition::Ack; 3]).await.unwrap();

    // File checkpoint written; source DB has NO meta table (read-only-source path).
    assert!(ckpt.exists());
    let meta_tables: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name LIKE 'mqb_cursors%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(meta_tables, 0);

    // Restart resumes from the file checkpoint -> nothing re-emitted.
    let mut reader2 = SqlxCursorReader::new(&config).await.unwrap();
    let again = reader2.receive_batch(10).await.unwrap();
    assert!(again.messages.is_empty());
}

// checkpoint_store pointing at a *different* database persists the cursor there, leaves the
// source DB untouched, and still resumes across a restart.
#[tokio::test]
async fn test_sqlx_cursor_reader_external_db_checkpoint() {
    let (_dir_a, url_a, pool_a) = setup_arbitrary_table(3).await;

    // A separate SQLite database used only for checkpoints.
    let dir_b = tempdir().unwrap();
    let path_b = dir_b.path().join("ckpt.db");
    let url_b = sqlite_url(&path_b);
    drop(tokio::fs::File::create(&path_b).await.unwrap());
    let pool_b = AnyPool::connect(&url_b).await.unwrap();

    let config = SqlxConfig {
        url: url_a.clone(),
        table: "orders".to_string(),
        cursor_column: Some("id".to_string()),
        cursor_id: Some("copy-1".to_string()),
        checkpoint_store: Some(url_b.clone()),
        ..Default::default()
    };

    let mut reader = SqlxCursorReader::new(&config).await.unwrap();
    let b = reader.receive_batch(10).await.unwrap();
    assert_eq!(b.messages.len(), 3);
    (b.commit)(vec![MessageDisposition::Ack; 3]).await.unwrap();

    // Cursor landed in the external DB, in the auto-unique table keyed by <source>:<id>.
    let last: String = sqlx::query_scalar(
        "SELECT last_value FROM mqb_cursors_orders WHERE cursor_id = 'orders:copy-1'",
    )
    .fetch_one(&pool_b)
    .await
    .unwrap();
    let stored: serde_json::Value = serde_json::from_str(&last).unwrap();
    assert_eq!(stored["value"], "int:3");
    assert_eq!(stored["source"], "sqlx:orders:id");

    // The source DB was never written to (no meta table).
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name LIKE 'mqb_cursors%'",
    )
    .fetch_one(&pool_a)
    .await
    .unwrap();
    assert_eq!(n, 0);

    // Restart resumes from the external checkpoint -> nothing re-emitted.
    let mut reader2 = SqlxCursorReader::new(&config).await.unwrap();
    assert!(reader2.receive_batch(10).await.unwrap().messages.is_empty());
}

// A schema-qualified source gets a hashed meta table, but keeps an unhashed one that exists.
#[tokio::test]
async fn a_qualified_source_keeps_an_existing_meta_table_and_hashes_a_new_one() {
    let meta_tables = |pool: AnyPool| async move {
        sqlx::query_scalar::<_, String>(
            "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'mqb_cursors%'",
        )
        .fetch_all(&pool)
        .await
        .unwrap()
    };
    let config = |url: &str| SqlxConfig {
        url: url.to_string(),
        table: "main.orders".to_string(),
        cursor_column: Some("id".to_string()),
        cursor_id: Some("copy-1".to_string()),
        ..Default::default()
    };

    let (_dir, url, pool) = setup_arbitrary_table(1).await;
    SqlxCursorReader::new(&config(&url)).await.unwrap();
    let created = meta_tables(pool).await;
    assert_eq!(created.len(), 1, "{created:?}");
    assert!(created[0].starts_with("mqb_cursors_main_orders_"));

    let (_dir, url, pool) = setup_arbitrary_table(1).await;
    sqlx::query(
        "CREATE TABLE mqb_cursors_main_orders (cursor_id TEXT PRIMARY KEY, last_value TEXT)",
    )
    .execute(&pool)
    .await
    .unwrap();
    SqlxCursorReader::new(&config(&url)).await.unwrap();
    assert_eq!(meta_tables(pool).await, ["mqb_cursors_main_orders"]);
}

#[tokio::test]
async fn a_sink_without_its_table_does_not_start() {
    let (_dir, url) = setup_db_file().await;
    let config = SqlxConfig {
        url,
        table: "not_created".to_string(),
        ..Default::default()
    };
    let err = SqlxPublisher::new(&config).await.err().unwrap();
    assert!(err.to_string().contains("auto_create_table"), "{err}");
    assert!(err.is::<crate::errors::InvalidConfig>(), "{err}");

    let positions = crate::route::RunPositions::default();
    let reconnect = crate::route::RUN_POSITIONS.scope(positions, async {
        assert!(SqlxPublisher::new(&config).await.is_err());
        SqlxPublisher::new(&config).await
    });
    assert!(
        reconnect.await.is_ok(),
        "a reconnect of a route that ran waits for the table"
    );
}

#[tokio::test]
async fn test_sqlx_roundtrip_delete() {
    let (_dir, url) = setup_db_file().await;

    let config = SqlxConfig {
        url: url.clone(),
        table: "messages".to_string(),
        delete_after_read: true,
        ..Default::default()
    };

    let publisher = SqlxPublisher::new(&config).await.unwrap();
    let msg_payload = b"hello sqlx".to_vec();
    let msg = CanonicalMessage::new(msg_payload.clone(), None);
    publisher.send(msg).await.unwrap();

    let mut consumer = SqlxConsumer::new(&config).await.unwrap();
    let received_batch = consumer.receive_batch(1).await.unwrap();
    assert_eq!(received_batch.messages.len(), 1);
    assert_eq!(received_batch.messages[0].payload.as_ref(), &msg_payload);

    (received_batch.commit)(vec![MessageDisposition::Ack])
        .await
        .unwrap();

    let pool = AnyPool::connect(&url).await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn a_cancelled_read_leaves_no_row_locked() {
    let (_dir, url) = setup_db_file().await;
    let config = SqlxConfig {
        url,
        table: "messages".to_string(),
        delete_after_read: true,
        ..Default::default()
    };
    let publisher = SqlxPublisher::new(&config).await.unwrap();
    for i in 0..3 {
        let message = CanonicalMessage::from(format!(r#"{{"n":{i}}}"#));
        publisher.send(message).await.unwrap();
    }
    let mut consumer = SqlxConsumer::new(&config).await.unwrap();
    crate::support::claim::tests::cancel_reads_everywhere(&mut consumer, 10, 3).await;

    // Full with the first two, it keeps one of them and reads on.
    #[cfg(feature = "filter")]
    {
        let mut filter =
            crate::middleware::filter::FilterConsumer::new(Box::new(consumer), "n > 0").unwrap();
        crate::support::claim::tests::cancel_reads_everywhere(&mut filter, 2, 2).await;
    }
}

fn weak_join_queue(url: String) -> crate::models::Endpoint {
    crate::models::Endpoint::new(crate::models::EndpointType::Sqlx(SqlxConfig {
        url,
        table: format!("weak_join_{}", fast_uuid_v7::gen_id()),
        delete_after_read: true,
        auto_create_table: true,
        ..Default::default()
    }))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_weak_join_leaves_no_row_locked() {
    let (_dir, url) = setup_db_file().await;
    crate::support::claim::tests::weak_join_stop_frees_open_members(weak_join_queue(url)).await;
}

/// Each run leaves its empty `weak_join_*` table behind.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a Postgres, MySQL or MariaDB at MQB_SQL_TEST_URL"]
async fn a_stopped_weak_join_leaves_no_server_row_locked() {
    let url = std::env::var("MQB_SQL_TEST_URL").expect("MQB_SQL_TEST_URL is set");
    crate::support::claim::tests::weak_join_stop_frees_open_members(weak_join_queue(url)).await;
}

/// The database aborts the release: another transaction holds its second row and wants its first.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a Postgres, MySQL or MariaDB at MQB_SQL_TEST_URL"]
async fn a_deadlock_leaves_no_released_server_row_locked() {
    let table = format!("release_deadlock_{}", fast_uuid_v7::gen_id());
    let config = SqlxConfig {
        url: std::env::var("MQB_SQL_TEST_URL").expect("MQB_SQL_TEST_URL is set"),
        table: table.clone(),
        auto_create_table: true,
        delete_after_read: true,
        ..Default::default()
    };
    let publisher = SqlxPublisher::new(&config).await.unwrap();
    let rows = (0..20).map(|_| CanonicalMessage::new(b"x".to_vec(), None));
    publisher.send_batch(rows.collect()).await.unwrap();
    let queue = SqlxConsumer::new(&config).await.unwrap().queue;

    let lock = |ids: &str| format!("UPDATE {table} SET locked_until = NOW() WHERE id {ids}");
    let probe = format!("SELECT id FROM {table} WHERE id = 1 FOR UPDATE SKIP LOCKED");
    let mut aborted = false;
    // The database picks which of the two it aborts, so again if it was the other one.
    for _ in 0..5 {
        assert!(!queue.claim(20).await.unwrap().is_empty());
        let mut other = queue.pool.begin().await.unwrap();
        sqlx::query(audited_sql(&lock("> 1")))
            .execute(&mut *other)
            .await
            .unwrap();
        let released = Arc::clone(&queue);
        let release = tokio::spawn(async move { released.release(&[1, 2]).await });
        // Once it holds row 1, its statement can only end with row 2, or aborted.
        let holds_row_1 = async {
            while sqlx::query(audited_sql(&probe))
                .fetch_optional(&queue.pool)
                .await
                .unwrap()
                .is_some()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), holds_row_1)
            .await
            .expect("the release locks row 1");
        let row_1 = sqlx::query(audited_sql(&lock("= 1")))
            .execute(&mut *other)
            .await;
        match row_1 {
            // Row 2 is still locked, so the release lost row 1 to an abort, not to its end.
            Ok(_) => aborted = true,
            Err(e) => assert!(is_deadlock_error(&e), "{e}"),
        }
        other.rollback().await.unwrap();
        release.await.unwrap();
        if aborted {
            break;
        }
    }
    assert!(aborted, "the database never aborted the release");

    let free = queue.get_pending_count().await.unwrap();
    sqlx::query(audited_sql(&format!("DROP TABLE {table}")))
        .execute(&queue.pool)
        .await
        .unwrap();
    assert_eq!(free, 2);
}

/// A replacement for a claim given up must not take the queue for empty while the server still
/// runs that claim.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a Postgres at MQB_SQL_TEST_URL"]
async fn a_claim_given_up_ends_on_the_server() {
    let table = format!("stuck_claim_{}", fast_uuid_v7::gen_id());
    let config = SqlxConfig {
        url: std::env::var("MQB_SQL_TEST_URL").expect("MQB_SQL_TEST_URL is set"),
        table: table.clone(),
        auto_create_table: true,
        delete_after_read: true,
        ..Default::default()
    };
    let publisher = SqlxPublisher::new(&config).await.unwrap();
    let row = CanonicalMessage::new(b"x".to_vec(), None);
    publisher.send(row).await.unwrap();
    let queue = SqlxConsumer::new(&config).await.unwrap().queue;
    let run = async |sql: String| {
        sqlx::raw_sql(audited_sql(&sql))
            .execute(&queue.pool)
            .await
            .unwrap();
    };
    run(format!(
        "CREATE FUNCTION {table}() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN PERFORM pg_sleep(30); RETURN NEW; END $$; \
         CREATE TRIGGER stuck BEFORE UPDATE ON {table} FOR EACH ROW EXECUTE FUNCTION {table}()"
    ))
    .await;

    let given_up = queue.claim_postgres(Duration::from_secs(2), 10).await;
    assert!(matches!(given_up, Err(ConsumerError::Connection(_))));
    run(format!("ALTER TABLE {table} DISABLE TRIGGER stuck")).await;
    let replacement = SqlxConsumer::new(&config).await.unwrap().queue;
    let claimed = replacement.claim(10).await.unwrap().len();
    run(format!("DROP TABLE {table}; DROP FUNCTION {table}()")).await;
    assert_eq!(claimed, 1);
}

/// The claim of another consumer has the same SQL and may be as old, but is not given up.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a Postgres at MQB_SQL_TEST_URL"]
async fn a_claim_given_up_leaves_other_consumers_alone() {
    let table = format!("slow_claim_{}", fast_uuid_v7::gen_id());
    let config = SqlxConfig {
        url: std::env::var("MQB_SQL_TEST_URL").expect("MQB_SQL_TEST_URL is set"),
        table: table.clone(),
        auto_create_table: true,
        delete_after_read: true,
        ..Default::default()
    };
    let publisher = SqlxPublisher::new(&config).await.unwrap();
    let rows = ["a", "b"].map(CanonicalMessage::from).into();
    publisher.send_batch(rows).await.unwrap();
    let queue = SqlxConsumer::new(&config).await.unwrap().queue;
    let other = SqlxConsumer::new(&config).await.unwrap().queue;
    let run = async |sql: String| {
        sqlx::raw_sql(audited_sql(&sql))
            .execute(&queue.pool)
            .await
            .unwrap();
    };
    run(format!(
        "CREATE FUNCTION {table}() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN PERFORM pg_sleep(5); RETURN NEW; END $$; \
         CREATE TRIGGER slow BEFORE UPDATE ON {table} FOR EACH ROW EXECUTE FUNCTION {table}()"
    ))
    .await;

    let (given_up, claimed) = tokio::join!(
        queue.claim_postgres(Duration::from_secs(2), 1),
        other.claim_postgres(LEASE, 1)
    );
    run(format!("DROP TABLE {table}; DROP FUNCTION {table}()")).await;
    assert!(matches!(given_up, Err(ConsumerError::Connection(_))));
    assert_eq!(claimed.unwrap().len(), 1);
}

/// A batch dropped too late to unlock its rows must not make the queue look empty, which would
/// end a drain.
#[tokio::test]
async fn a_read_waits_for_rows_that_were_not_unlocked() {
    let (_dir, url) = setup_db_file().await;
    let config = SqlxConfig {
        url,
        table: "messages".to_string(),
        delete_after_read: true,
        ..Default::default()
    };
    let publisher = SqlxPublisher::new(&config).await.unwrap();
    publisher.send("late".into()).await.unwrap();
    let mut consumer = SqlxConsumer::new(&config).await.unwrap();
    let batch = consumer.receive_batch(1).await.unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(55)).await;
    tokio::time::resume();
    drop(batch);

    let pool = consumer.queue.pool.clone();
    let lease_ends = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        sqlx::query("UPDATE messages SET locked_until = NULL")
            .execute(&pool)
            .await
            .unwrap();
    };
    let (batch, ()) = tokio::join!(consumer.receive_batch(1), lease_ends);
    assert_eq!(batch.unwrap().messages.len(), 1);
}

#[tokio::test]
async fn test_sqlx_roundtrip_no_delete() {
    let (_dir, url) = setup_db_file().await;

    let config = SqlxConfig {
        url: url.clone(),
        table: "messages".to_string(),
        delete_after_read: false,
        ..Default::default()
    };

    let publisher = SqlxPublisher::new(&config).await.unwrap();
    let msg_payload = b"hello sqlx no delete".to_vec();
    let msg = CanonicalMessage::new(msg_payload.clone(), None);
    publisher.send(msg).await.unwrap();

    let mut consumer = SqlxConsumer::new(&config).await.unwrap();
    let received_batch = consumer.receive_batch(1).await.unwrap();
    assert_eq!(received_batch.messages.len(), 1);

    (received_batch.commit)(vec![MessageDisposition::Ack])
        .await
        .unwrap();

    let pool = AnyPool::connect(&url).await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn test_parse_insert_template_no_tokens() {
    let (q, sources) =
        parse_insert_template("INSERT INTO t (payload) VALUES (?)", "SQLite").unwrap();
    assert_eq!(q, "INSERT INTO t (payload) VALUES (?)");
    assert!(sources.is_empty());
}

#[test]
fn test_parse_insert_template_single_metadata() {
    let (q, sources) =
        parse_insert_template("INSERT INTO t (a) VALUES (${metadata:x})", "PostgreSQL").unwrap();
    assert_eq!(q, "INSERT INTO t (a) VALUES ($1)");
    assert_eq!(sources, vec![ColumnSource::Metadata("x".to_string())]);
}

#[test]
fn test_parse_insert_template_mixed_dialects() {
    let tpl = "INSERT INTO t (a, b) VALUES (${metadata:a}, ${payload:b})";
    let expected = vec![
        ColumnSource::Metadata("a".to_string()),
        ColumnSource::Payload("b".to_string()),
    ];

    let (q, s) = parse_insert_template(tpl, "PostgreSQL").unwrap();
    assert_eq!(q, "INSERT INTO t (a, b) VALUES ($1, $2)");
    assert_eq!(s, expected);

    let (q, s) = parse_insert_template(tpl, "MySQL").unwrap();
    assert_eq!(q, "INSERT INTO t (a, b) VALUES (?, ?)");
    assert_eq!(s, expected);
}

#[test]
fn test_parse_insert_template_malformed() {
    assert!(parse_insert_template("VALUES (${metadata:x)", "SQLite").is_err()); // unclosed
    assert!(parse_insert_template("VALUES (${bogus:x})", "SQLite").is_err()); // bad prefix
    assert!(parse_insert_template("VALUES (${metadata})", "SQLite").is_err()); // no ':'
    assert!(parse_insert_template("VALUES (${payload:})", "SQLite").is_err());
    // empty field
}

#[test]
fn test_resolve_source_metadata() {
    let mut msg = CanonicalMessage::new(b"{}".to_vec(), None);
    msg.set_metadata("k", "v");
    let json = serde_json::from_slice(&msg.payload).ok();
    assert_eq!(
        resolve_source(&msg, &ColumnSource::Metadata("k".to_string()), &json),
        BindValue::Text("v".to_string())
    );
    assert_eq!(
        resolve_source(&msg, &ColumnSource::Metadata("nope".to_string()), &json),
        BindValue::Null
    );
}

#[test]
fn test_resolve_source_payload_types() {
    let msg = CanonicalMessage::new(
        br#"{"s":"x","i":5,"f":1.5,"b":true,"arr":[1],"n":null}"#.to_vec(),
        None,
    );
    let json = serde_json::from_slice(&msg.payload).ok();
    let p = |f: &str| resolve_source(&msg, &ColumnSource::Payload(f.to_string()), &json);
    assert_eq!(p("s"), BindValue::Text("x".to_string()));
    assert_eq!(p("i"), BindValue::Int(5));
    assert_eq!(p("f"), BindValue::Float(1.5));
    assert_eq!(p("b"), BindValue::Bool(true));
    assert_eq!(p("arr"), BindValue::Null);
    assert_eq!(p("n"), BindValue::Null);
    assert_eq!(p("missing"), BindValue::Null);
}

#[cfg(feature = "float-roundtrip")]
#[test]
fn test_resolve_source_f64_bit_exact() {
    // A JSON payload number survives parse+bind bit-for-bit *only* with the
    // opt-in `float-roundtrip` feature. Default serde_json parsing loses ~1 ULP
    // on ~19% of 17-significant-digit doubles, so this test is gated on the feature.
    for g in 1..20_000i64 {
        let truth = (g as f64) / 7.0;
        // Written the way ryu-shortest (serde_json output, Postgres text) does.
        let payload = format!(r#"{{"ratio":{truth}}}"#);
        let msg = CanonicalMessage::new(payload.into_bytes(), None);
        let json = serde_json::from_slice(&msg.payload).ok();
        let bound = resolve_source(&msg, &ColumnSource::Payload("ratio".to_string()), &json);
        // g divisible by 7 renders as an integer literal ("1", not "1.0") and binds
        // as Int; every other value must survive parse+bind bit-for-bit as a Float.
        match bound {
            BindValue::Int(i) => assert_eq!(i as f64, truth, "int mismatch g={g}"),
            BindValue::Float(f) => assert_eq!(
                f.to_bits(),
                truth.to_bits(),
                "ULP loss binding g={g}: got {f}, want {truth}"
            ),
            other => panic!("expected numeric for g={g}, got {other:?}"),
        }
    }
}

#[test]
fn test_deterministic_sqlstate_classification() {
    // Deterministic (dead-letter, never retry): syntax/type, data-exception, integrity.
    for code in [
        "42804", "42601", "42703", "42P01", "22P02", "22003", "23505", "21000",
    ] {
        assert!(
            is_deterministic_sqlstate(code),
            "{code} should be permanent"
        );
    }
    // Transient (retry): connection, deadlock/serialization, resources, operator intervention.
    for code in [
        "08006", "08003", "40001", "40P01", "53300", "57P03", "55006",
    ] {
        assert!(
            !is_deterministic_sqlstate(code),
            "{code} should be transient"
        );
    }
    // Too-short / unknown codes must not be misclassified as permanent.
    assert!(!is_deterministic_sqlstate(""));
    assert!(!is_deterministic_sqlstate("4"));
}

// Issue 3 (regression): a SQLite schema error (missing column/table) reports no
// Postgres SQLSTATE, so it must be classified permanent via its message — otherwise
// the consumer wraps it as a retryable Connection error and reconnect-loops forever.
#[tokio::test]
async fn test_classify_sqlite_schema_error_is_permanent() {
    use sqlx::Connection;
    sqlx::any::install_default_drivers();
    let mut conn = sqlx::AnyConnection::connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query("CREATE TABLE items (id INTEGER PRIMARY KEY, payload BLOB)")
        .execute(&mut conn)
        .await
        .unwrap();

    // Missing column (the `locked_until` lease column queue mode expects). `AnyRow`
    // is not `Debug`, so extract the error via match rather than `unwrap_err`.
    let missing_col = match sqlx::query("SELECT locked_until FROM items")
        .fetch_all(&mut conn)
        .await
    {
        Ok(_) => panic!("expected a missing-column error"),
        Err(e) => e,
    };
    assert!(
        matches!(
            classify_sql_consumer_error(missing_col),
            ConsumerError::Permanent(_)
        ),
        "missing column must be permanent, not a retryable Connection error"
    );

    // Missing table.
    let missing_table = match sqlx::query("SELECT id FROM does_not_exist")
        .fetch_all(&mut conn)
        .await
    {
        Ok(_) => panic!("expected a missing-table error"),
        Err(e) => e,
    };
    assert!(
        matches!(
            classify_sql_consumer_error(missing_table),
            ConsumerError::Permanent(_)
        ),
        "missing table must be permanent"
    );

    conn.close().await.unwrap();
}

#[test]
fn test_resolve_source_no_fallback() {
    // Payload source must NOT fall back to metadata and vice versa.
    let mut msg = CanonicalMessage::new(b"not json".to_vec(), None);
    msg.set_metadata("k", "meta");
    let json: Option<serde_json::Value> = serde_json::from_slice(&msg.payload).ok();
    assert!(json.is_none());
    // payload:k -> Null even though metadata has "k"
    assert_eq!(
        resolve_source(&msg, &ColumnSource::Payload("k".to_string()), &json),
        BindValue::Null
    );
}

#[test]
fn test_insert_template_preserves_explicit_cast() {
    // Regression for numeric/timestamptz round-trips: an explicit `::type` cast written
    // next to a token must survive verbatim into the generated SQL. The sqlx `Any` driver
    // reads Postgres numeric/timestamptz as text, so the payload carries a JSON string that
    // Postgres won't implicitly cast on insert — the `::cast` is the supported escape hatch.
    let (sql, sources) = parse_insert_template(
        "INSERT INTO dst (id, amount, created_at) \
         VALUES (${payload:id}, ${payload:amount}::numeric, ${payload:created_at}::timestamptz)",
        "PostgreSQL",
    )
    .unwrap();
    assert_eq!(
        sql,
        "INSERT INTO dst (id, amount, created_at) VALUES ($1, $2::numeric, $3::timestamptz)"
    );
    assert_eq!(sources.len(), 3);
}

// Live round-trip proving text -> numeric/timestamptz works via the `::cast` escape hatch
// through the real publisher. Requires a Postgres reachable at MQB_PG_TEST_URL.
// e.g. MQB_PG_TEST_URL=postgres://postgres:pw@localhost:55432/t cargo test --features sqlx \
//        --lib sqlx_numeric_timestamptz_roundtrip -- --ignored --nocapture
#[tokio::test]
#[ignore]
async fn sqlx_numeric_timestamptz_roundtrip() {
    let Ok(url) = std::env::var("MQB_PG_TEST_URL") else {
        eprintln!("MQB_PG_TEST_URL not set; skipping");
        return;
    };
    sqlx::any::install_default_drivers();
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("DROP TABLE IF EXISTS dst_rt")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE dst_rt (id bigint, amount numeric, created_at timestamptz)")
        .execute(&pool)
        .await
        .unwrap();

    let config = SqlxConfig {
        url: url.clone(),
        table: "dst_rt".to_string(),
        insert_query: Some(
            "INSERT INTO dst_rt (id, amount, created_at) VALUES \
             (${payload:id}, ${payload:amount}::numeric, ${payload:created_at}::timestamptz)"
                .to_string(),
        ),
        ..Default::default()
    };
    let publisher = SqlxPublisher::new(&config).await.unwrap();

    // The sqlx source serializes numeric/timestamptz as JSON *strings* (text projection).
    let msg = CanonicalMessage::new(
        br#"{"id":1,"amount":"1.25","created_at":"2020-01-01 00:00:01+00"}"#.to_vec(),
        None,
    );
    publisher.send(msg).await.unwrap();

    let row = sqlx::query(
        "SELECT id, amount::text AS amount, created_at::text AS created_at FROM dst_rt",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let id: i64 = row.get("id");
    let amount: String = row.get("amount");
    let created_at: String = row.get("created_at");
    assert_eq!(id, 1);
    assert_eq!(amount, "1.25");
    assert!(
        created_at.starts_with("2020-01-01 00:00:01"),
        "got {created_at}"
    );
}

#[tokio::test]
async fn test_sqlx_multicolumn_insert() {
    let (_dir, url) = setup_db_file().await;
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE orders (sku TEXT, qty INTEGER, cust TEXT)")
        .execute(&pool)
        .await
        .unwrap();

    let config = SqlxConfig {
            url: url.clone(),
            table: "orders".to_string(),
            insert_query: Some(
                "INSERT INTO orders (sku, qty, cust) VALUES (${payload:sku}, ${payload:qty}, ${metadata:cust})"
                    .to_string(),
            ),
            ..Default::default()
        };
    let publisher = SqlxPublisher::new(&config).await.unwrap();

    let mut msg = CanonicalMessage::new(br#"{"sku":"abc","qty":7}"#.to_vec(), None);
    msg.set_metadata("cust", "c1");
    publisher.send(msg).await.unwrap();

    let row = sqlx::query("SELECT sku, qty, cust FROM orders")
        .fetch_one(&pool)
        .await
        .unwrap();
    let sku: String = row.get("sku");
    let qty: i64 = row.get("qty");
    let cust: String = row.get("cust");
    assert_eq!(sku, "abc");
    assert_eq!(qty, 7);
    assert_eq!(cust, "c1");
}

#[tokio::test]
async fn test_sqlx_multicolumn_non_json_payload_nulls() {
    let (_dir, url) = setup_db_file().await;
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE t (a TEXT, b TEXT)")
        .execute(&pool)
        .await
        .unwrap();

    let config = SqlxConfig {
        url: url.clone(),
        table: "t".to_string(),
        insert_query: Some("INSERT INTO t (a, b) VALUES (${metadata:a}, ${payload:b})".to_string()),
        ..Default::default()
    };
    let publisher = SqlxPublisher::new(&config).await.unwrap();

    let mut msg = CanonicalMessage::new(b"raw non-json".to_vec(), None);
    msg.set_metadata("a", "meta_a");
    publisher.send(msg).await.unwrap();

    let row = sqlx::query("SELECT a, b FROM t")
        .fetch_one(&pool)
        .await
        .unwrap();
    let a: String = row.get("a");
    let b: Option<String> = row.get("b");
    assert_eq!(a, "meta_a");
    assert_eq!(b, None); // payload not JSON -> NULL, no fallback to metadata
}

#[tokio::test]
async fn test_sqlx_multicolumn_batch() {
    let (_dir, url) = setup_db_file().await;
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE t (a TEXT, b INTEGER)")
        .execute(&pool)
        .await
        .unwrap();

    let config = SqlxConfig {
        url: url.clone(),
        table: "t".to_string(),
        insert_query: Some("INSERT INTO t (a, b) VALUES (${metadata:a}, ${payload:b})".to_string()),
        ..Default::default()
    };
    let publisher = SqlxPublisher::new(&config).await.unwrap();

    let mut msgs = Vec::new();
    for i in 0..3 {
        let mut m = CanonicalMessage::new(format!("{{\"b\":{}}}", i * 10).into_bytes(), None);
        m.set_metadata("a", format!("row{}", i));
        msgs.push(m);
    }
    publisher.send_batch(msgs).await.unwrap();

    let rows = sqlx::query("SELECT a, b FROM t ORDER BY b")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(rows.len(), 3);
    for (i, row) in rows.iter().enumerate() {
        let a: String = row.get("a");
        let b: i64 = row.get("b");
        assert_eq!(a, format!("row{}", i));
        assert_eq!(b, (i as i64) * 10);
    }
}

#[tokio::test]
async fn token_insert_splits_a_batch_over_the_bind_limit() {
    let (_dir, url) = setup_db_file().await;
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE t (a INTEGER, b INTEGER)")
        .execute(&pool)
        .await
        .unwrap();
    let config = SqlxConfig {
        url: url.clone(),
        table: "t".to_string(),
        insert_query: Some("INSERT INTO t (a, b) VALUES (${payload:a}, ${payload:b})".to_string()),
        ..Default::default()
    };
    let publisher = SqlxPublisher::new(&config).await.unwrap();

    let msgs = (0..20_000)
        .map(|i| CanonicalMessage::new(format!(r#"{{"a":{i},"b":{i}}}"#).into_bytes(), None))
        .collect();
    publisher.send_batch(msgs).await.unwrap();

    let row = sqlx::query("SELECT COUNT(*) AS n, COUNT(DISTINCT a) AS d FROM t")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(row.get::<i64, _>("n"), 20_000);
    assert_eq!(row.get::<i64, _>("d"), 20_000);
}

// Regression (issue #71): a table written by the publisher with `auto_create_table` must be
// readable by this library's own cursor reader. The generated DDL declares `locked_until`/
// `created_at` as DATETIME, which the `Any` driver refuses to decode, so `SELECT *` failed the
// whole read. The projection now casts those columns to TEXT.
#[tokio::test]
async fn test_sqlx_auto_created_table_is_cursor_readable() {
    sqlx::any::install_default_drivers();
    let dir = tempdir().unwrap();
    let path = dir.path().join("roundtrip.db");
    let url = sqlite_url(&path);
    drop(tokio::fs::File::create(&path).await.unwrap());

    let config = SqlxConfig {
        url: url.clone(),
        table: "orders".to_string(),
        auto_create_table: true,
        ..Default::default()
    };
    let publisher = SqlxPublisher::new(&config).await.unwrap();
    publisher
        .send_batch(
            (1..=3)
                .map(|i| CanonicalMessage::new(format!("row{i}").into_bytes(), None))
                .collect(),
        )
        .await
        .unwrap();

    let read_config = SqlxConfig {
        url,
        table: "orders".to_string(),
        cursor_column: Some("id".to_string()),
        ..Default::default()
    };
    let mut reader = SqlxCursorReader::new(&read_config).await.unwrap();
    let batch = reader.receive_batch(10).await.unwrap();
    assert_eq!(batch.messages.len(), 3);
    let v: serde_json::Value = serde_json::from_slice(&batch.messages[0].payload).unwrap();
    assert_eq!(v["id"], 1);
    // The DATETIME columns survive as strings rather than aborting the read. `is_some()`
    // alone would also pass on a JSON null, which is what a failed cast looks like.
    assert!(
        v["created_at"].as_str().is_some(),
        "got {}",
        v["created_at"]
    );
    assert!(v["locked_until"].is_null());
}

// A DATETIME cursor column is now readable on SQLite (the projection casts it to TEXT),
// so the cursor value round-trips as text while `WHERE`/`ORDER BY` still compare the raw
// column. Pin that resume neither skips nor re-emits rows.
#[tokio::test]
async fn test_sqlx_cursor_reader_datetime_cursor_column_resumes() {
    sqlx::any::install_default_drivers();
    let dir = tempdir().unwrap();
    let path = dir.path().join("dtcursor.db");
    let url = sqlite_url(&path);
    drop(tokio::fs::File::create(&path).await.unwrap());
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE events (id INTEGER PRIMARY KEY, ts DATETIME, note TEXT)")
        .execute(&pool)
        .await
        .unwrap();
    for (i, ts) in [
        "2026-08-16 10:00:00",
        "2026-08-16 10:00:01",
        "2026-08-16 10:00:02",
        "2026-08-16 10:00:03",
    ]
    .iter()
    .enumerate()
    {
        sqlx::query("INSERT INTO events (id, ts, note) VALUES (?, ?, ?)")
            .bind((i + 1) as i64)
            .bind(*ts)
            .bind(format!("n{i}"))
            .execute(&pool)
            .await
            .unwrap();
    }

    let config = SqlxConfig {
        url,
        table: "events".to_string(),
        cursor_column: Some("ts".to_string()),
        cursor_id: Some("dt-1".to_string()),
        ..Default::default()
    };
    let mut reader = SqlxCursorReader::new(&config).await.unwrap();
    let b1 = reader.receive_batch(2).await.unwrap();
    assert_eq!(b1.messages.len(), 2);
    (b1.commit)(vec![MessageDisposition::Ack; 2]).await.unwrap();

    // Resume from the *checkpoint*, not the in-memory cursor: a text-encoded timestamp has
    // to survive save/load/decode, which reading on through the same reader never exercises.
    drop(reader);
    let mut reader = SqlxCursorReader::new(&config).await.unwrap();
    let b2 = reader.receive_batch(2).await.unwrap();
    let notes: Vec<String> = b2
        .messages
        .iter()
        .map(|m| {
            serde_json::from_slice::<serde_json::Value>(&m.payload).unwrap()["note"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(
        notes,
        vec!["n2", "n3"],
        "resume must continue, not repeat or skip"
    );
    (b2.commit)(vec![MessageDisposition::Ack; 2]).await.unwrap();

    let b3 = reader.receive_batch(2).await.unwrap();
    assert!(b3.messages.is_empty(), "drained");
}

#[tokio::test]
async fn test_sqlx_auto_create_rejects_tokens() {
    let (_dir, url) = setup_db_file().await;
    let config = SqlxConfig {
        url,
        table: "t".to_string(),
        auto_create_table: true,
        insert_query: Some("INSERT INTO t (a) VALUES (${payload:a})".to_string()),
        ..Default::default()
    };
    assert!(SqlxPublisher::new(&config).await.is_err());
}

// Regression for the chaos-test message loss: only genuine constraint violations may be
// classified NonRetryable (dead-lettered). Every other database error — crucially the
// operational errors a broker restart/failover produces, e.g. MySQL 1053 "server shutdown in
// progress", which surface with `ErrorKind::Other` — must stay Retryable so in-flight messages
// are re-driven instead of silently dropped. Errors are produced by the real driver, which also
// verifies the `Any` driver actually reports `UniqueViolation` (the production fix relies on it).
#[tokio::test]
async fn test_classify_sql_error_constraint_is_nonretryable_others_retryable() {
    use sqlx::error::ErrorKind;
    sqlx::any::install_default_drivers();
    let dir = tempdir().unwrap();
    let path = dir.path().join("classify.db");
    let url = sqlite_url(&path);
    drop(tokio::fs::File::create(&path).await.unwrap());
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE t (id INTEGER PRIMARY KEY)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO t (id) VALUES (1)")
        .execute(&pool)
        .await
        .unwrap();

    // A duplicate primary key is deterministic: retrying can never succeed -> NonRetryable.
    let dup = sqlx::query("INSERT INTO t (id) VALUES (1)")
        .execute(&pool)
        .await
        .unwrap_err();
    assert_eq!(
        dup.as_database_error().unwrap().kind(),
        ErrorKind::UniqueViolation
    );
    assert!(matches!(
        classify_sql_error(dup),
        PublisherError::NonRetryable(_)
    ));

    // A missing table is the route's fault, not the message's: dropping and acking every
    // row would lose them all, so it is retried until the table exists. (SQLite reports it
    // as a bare SQLITE_ERROR with no SQLSTATE, so this exercises the message fallback.)
    let table = sqlx::query("INSERT INTO no_such_table (id) VALUES (1)")
        .execute(&pool)
        .await
        .unwrap_err();
    assert!(table.as_database_error().is_some());
    assert!(matches!(
        classify_sql_error(table),
        PublisherError::Retryable(_)
    ));

    // A missing column can depend on the message, so it stays a per-message failure.
    let column = sqlx::query("INSERT INTO t (no_such_column) VALUES (1)")
        .execute(&pool)
        .await
        .unwrap_err();
    assert!(matches!(
        classify_sql_error(column),
        PublisherError::NonRetryable(_)
    ));

    // Operational failures (a broker restart/failover, e.g. MySQL 1053 SQLSTATE `08S01`) and
    // transport-level errors (pool exhaustion, I/O) are transient -> must stay Retryable.
    assert!(matches!(
        classify_sql_error(sqlx::Error::PoolTimedOut),
        PublisherError::Retryable(_)
    ));
}

/// A stale pooled connection (the failure mode `test_before_acquire: false` trades away)
/// surfaces as a transport error, not a SQL one. Both classifiers must treat it as
/// transient so the route reconnects instead of dead-lettering a message that never ran.
#[test]
fn test_connection_level_failures_stay_retryable() {
    let transport = || {
        [
            sqlx::Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
            sqlx::Error::Io(std::io::Error::from(std::io::ErrorKind::BrokenPipe)),
            sqlx::Error::PoolClosed,
            sqlx::Error::PoolTimedOut,
        ]
    };
    for e in transport() {
        let label = e.to_string();
        assert!(
            matches!(classify_sql_error(e), PublisherError::Retryable(_)),
            "sink must retry '{label}'"
        );
    }
    for e in transport() {
        let label = e.to_string();
        assert!(
            matches!(classify_sql_consumer_error(e), ConsumerError::Connection(_)),
            "source must reconnect on '{label}'"
        );
    }
}

#[tokio::test]
async fn test_sqlx_status() {
    let (_dir, url) = setup_db_file().await;
    let config = SqlxConfig {
        url: url.clone(),
        table: "messages".to_string(),
        ..Default::default()
    };

    let publisher = SqlxPublisher::new(&config).await.unwrap();
    let status = publisher.status().await;
    assert!(status.healthy);
    assert_eq!(status.target, "messages");
    assert!(status.details.get("driver").is_some());
}

#[cfg(feature = "dedup")]
#[tokio::test]
async fn sql_dedup_store_reserve_mark_and_expire() {
    sqlx::any::install_default_drivers();
    let dir = tempdir().unwrap();
    let path = dir.path().join("dedup.db");
    drop(tokio::fs::File::create(&path).await.unwrap());
    let url = sqlite_url(&path);

    let store = build_sql_dedup_store(&url, None, 60, "test_route", false)
        .await
        .unwrap();

    let key = 12345u128.to_be_bytes();
    let now = 1_000u64;

    use crate::middleware::deduplication::Reservation;

    // First sight -> claimed.
    assert_eq!(
        store.reserve(&key, now).await.unwrap(),
        Reservation::Claimed
    );
    // Same key while the claim is live -> held by an uncommitted delivery, not a duplicate.
    assert_eq!(
        store.reserve(&key, now).await.unwrap(),
        Reservation::InFlight
    );
    // Promote to processed; a duplicate within the 60s TTL.
    store.mark_processed(&key, now).await;
    assert_eq!(
        store.reserve(&key, now).await.unwrap(),
        Reservation::Processed
    );

    // A different key is unaffected.
    let other = 999u128.to_be_bytes();
    assert_eq!(
        store.reserve(&other, now).await.unwrap(),
        Reservation::Claimed
    );

    // Once the processed TTL has elapsed, the key is reclaimable.
    assert_eq!(
        store.reserve(&key, now + 61).await.unwrap(),
        Reservation::Claimed
    );

    // A released claim is reclaimable at once, so a nacked message is redelivered.
    store.release(&key).await;
    assert_eq!(
        store.reserve(&key, now + 61).await.unwrap(),
        Reservation::Claimed
    );

    // An expired claim (a crashed holder) is reclaimable after the lease.
    let lease = crate::middleware::deduplication::PENDING_TTL_SECS;
    assert_eq!(
        store.reserve(&other, now + lease - 1).await.unwrap(),
        Reservation::InFlight
    );
    assert_eq!(
        store.reserve(&other, now + lease).await.unwrap(),
        Reservation::Claimed
    );
}

#[cfg(feature = "dedup")]
#[tokio::test(flavor = "multi_thread")]
async fn sql_dedup_store_creates_a_missing_sqlite_file() {
    sqlx::any::install_default_drivers();
    let dir = tempdir().unwrap();
    let path = dir.path().join("dedup_new.db");
    let store = build_sql_dedup_store(&sqlite_url(&path), None, 60, "new_route", false)
        .await
        .unwrap();
    store.reserve(b"k", 1_000).await.unwrap();
    assert!(path.exists());
}

#[cfg(feature = "dedup")]
#[tokio::test(flavor = "multi_thread")]
async fn sql_dedup_store_batches_match_the_per_key_states() {
    use crate::middleware::deduplication::Reservation::{Claimed, InFlight, Processed};
    sqlx::any::install_default_drivers();
    let dir = tempdir().unwrap();
    let path = dir.path().join("dedup_batch.db");
    drop(tokio::fs::File::create(&path).await.unwrap());
    let store = build_sql_dedup_store(&sqlite_url(&path), None, 60, "batch_route", false)
        .await
        .unwrap();
    let now = 1_000u64;
    let keys = |names: &[&str]| {
        names
            .iter()
            .map(|n| n.as_bytes().to_vec())
            .collect::<Vec<_>>()
    };

    store.reserve(b"held", now).await.unwrap();
    store.reserve(b"done", now).await.unwrap();
    store.mark_processed(b"done", now).await;
    store.reserve(b"old", now - 100).await.unwrap();
    store.mark_processed(b"old", now - 100).await;

    let batch = keys(&["new1", "held", "done", "old", "new2"]);
    assert_eq!(
        store.reserve_many(&batch, now).await.unwrap(),
        vec![Claimed, InFlight, Processed, Claimed, Claimed]
    );

    // Release drops only claims; a missing row on commit is inserted instead.
    store.release_many(&keys(&["new1", "done", "new2"])).await;
    assert_eq!(
        store
            .reserve_many(&keys(&["new1", "done"]), now)
            .await
            .unwrap(),
        vec![Claimed, Processed]
    );
    store
        .mark_processed_many(&keys(&["new1", "new2"]), now)
        .await;
    assert_eq!(
        store
            .reserve_many(&keys(&["new1", "new2"]), now)
            .await
            .unwrap(),
        vec![Processed, Processed]
    );

    // Two instances racing on one batch: every key is claimed exactly once.
    let contested: Vec<Vec<u8>> = (0..200).map(|i| format!("race{i}").into_bytes()).collect();
    let (a, b) = tokio::join!(
        store.reserve_many(&contested, now),
        store.reserve_many(&contested, now)
    );
    for (a, b) in a.unwrap().into_iter().zip(b.unwrap()) {
        assert!(
            matches!((a, b), (Claimed, InFlight) | (InFlight, Claimed)),
            "{a:?} / {b:?}"
        );
    }
}

#[cfg(feature = "dedup")]
#[tokio::test]
async fn sql_dedup_store_keeps_replies_and_migrates_an_existing_table() {
    sqlx::any::install_default_drivers();
    let dir = tempdir().unwrap();
    let path = dir.path().join("dedup_replay.db");
    drop(tokio::fs::File::create(&path).await.unwrap());
    let url = sqlite_url(&path);

    // A table created before `replay_response` has no response column.
    let plain = build_sql_dedup_store(&url, None, 60, "replay_route", false)
        .await
        .unwrap();
    plain.mark_processed(b"old", 1_000).await;
    drop(plain);

    let store = build_sql_dedup_store(&url, None, 60, "replay_route", true)
        .await
        .unwrap();
    assert_eq!(store.stored_response(b"old").await, None);

    store
        .mark_processed_with_response(b"k", 1_000, b"reply")
        .await;
    assert_eq!(
        store.stored_response(b"k").await.as_deref(),
        Some(&b"reply"[..])
    );

    // A plain ack after expiry supersedes the stale reply.
    store.mark_processed(b"k", 2_000).await;
    assert_eq!(store.stored_response(b"k").await, None);
}

#[test]
fn values_tuple_repeats_per_row_with_its_expressions() {
    let row = |tuple: &str, driver: &str, per_row: usize, offset: usize| {
        let template = tuple_template(tuple, driver, per_row)?;
        let mut out = String::new();
        render_tuple(&template, driver, offset, &mut out);
        Some(out)
    };
    let pg = "(CAST($1 AS bigint), decode($2, 'base64 $9'), $3::timestamp, now())";
    assert_eq!(
        row(pg, "PostgreSQL", 3, 3).as_deref(),
        Some("(CAST($4 AS bigint), decode($5, 'base64 $9'), $6::timestamp, now())")
    );
    assert_eq!(
        row("(?, unhex(?))", "SQLite", 2, 2).as_deref(),
        Some("(?, unhex(?))")
    );
    // Placeholders other than exactly 1..=per_row, or SQL the scan does not follow.
    assert_eq!(row("($1, $1)", "PostgreSQL", 2, 0), None);
    assert_eq!(row("($1)", "PostgreSQL", 2, 0), None);
    assert_eq!(row("($1, $$x$$)", "PostgreSQL", 1, 0), None);
    assert_eq!(row("($1, E'a\\'b')", "PostgreSQL", 1, 0), None);
    assert_eq!(row("($1 -- c\n)", "PostgreSQL", 1, 0), None);
    assert_eq!(row("", "PostgreSQL", 1, 0), None);
}

/// The batch path used to regenerate the VALUES tuple as bare placeholders, which
/// dropped the `decode(…)`/cast a binary column needs and bound the raw text instead.
#[tokio::test]
async fn batch_insert_keeps_an_expression_in_the_values_tuple() {
    let (_dir, url) = setup_db_file().await;
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE t (label TEXT, blob BLOB)")
        .execute(&pool)
        .await
        .unwrap();

    let config = SqlxConfig {
        url: url.clone(),
        table: "t".to_string(),
        insert_query: Some(
            "INSERT INTO t (label, blob) VALUES (${payload:label}, unhex(${payload:hex}))"
                .to_string(),
        ),
        ..Default::default()
    };
    let publisher = SqlxPublisher::new(&config).await.unwrap();

    publisher
        .send_batch(vec![
            CanonicalMessage::new(br#"{"label":"a","hex":"414243"}"#.to_vec(), None),
            CanonicalMessage::new(br#"{"label":"b","hex":"444546"}"#.to_vec(), None),
        ])
        .await
        .unwrap();

    let rows = sqlx::query("SELECT label, CAST(blob AS TEXT) AS blob FROM t ORDER BY label")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    let first: String = rows[0].get("blob");
    let second: String = rows[1].get("blob");
    assert_eq!(first, "ABC", "the unhex() call was dropped from the tuple");
    assert_eq!(second, "DEF");
}

/// An embedded NUL used to reach the driver, which dropped the bind and stored SQL
/// NULL while the route reported success.
#[tokio::test]
async fn embedded_nul_in_a_bound_value_is_rejected() {
    let (_dir, url) = setup_db_file().await;
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE t (val TEXT)")
        .execute(&pool)
        .await
        .unwrap();

    let config = SqlxConfig {
        url: url.clone(),
        table: "t".to_string(),
        insert_query: Some("INSERT INTO t (val) VALUES (${payload:val})".to_string()),
        ..Default::default()
    };
    let publisher = SqlxPublisher::new(&config).await.unwrap();

    // The JSON escape below decodes to a real NUL inside the string value.
    let msg = CanonicalMessage::new(br#"{"val":"before\u0000after"}"#.to_vec(), None);
    let err = publisher.send(msg).await.unwrap_err();
    assert!(
        matches!(err, PublisherError::NonRetryable(_)),
        "expected a non-retryable rejection, got {err}"
    );
    assert!(err.to_string().contains("NUL"), "{err}");

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM t")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0, "the row must not land at all");
}

// --- `source_metadata`: the polling cursor as a replay position ---

#[tokio::test]
async fn test_sqlx_cursor_reader_stamps_source_positions() {
    use crate::support::source_ranges::SourcePosition;

    let (_dir, url, _pool) = setup_arbitrary_table(3).await;
    let config = SqlxConfig {
        url,
        table: "orders".to_string(),
        cursor_column: Some("id".to_string()),
        source_metadata: true,
        ..Default::default()
    };
    let mut reader = SqlxCursorReader::new(&config).await.unwrap();

    let batch = reader.receive_batch(3).await.unwrap();
    assert_eq!(batch.messages.len(), 3);
    assert_eq!(
        batch.messages[0].get_metadata("mqb.src.sqlx_table"),
        Some("orders")
    );

    // The cursor value is the offset itself, so the rows form one contiguous run and an
    // idempotent sink names them as a single object.
    let positions: Vec<u64> = batch
        .messages
        .iter()
        .map(|m| SourcePosition::from_message(m).unwrap().offset)
        .collect();
    assert_eq!(positions, vec![1, 2, 3]);
}

/// A repeated cursor value would resolve two rows to one source position, and the sink
/// drops the second. Reading it is what fails, not the silent drop later.
#[tokio::test]
async fn test_sqlx_cursor_reader_rejects_non_unique_cursor_for_source_metadata() {
    sqlx::any::install_default_drivers();
    let dir = tempdir().unwrap();
    let path = dir.path().join("dup_meta.db");
    let url = sqlite_url(&path);
    drop(tokio::fs::File::create(&path).await.unwrap());
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE events (id INTEGER PRIMARY KEY, ts INTEGER)")
        .execute(&pool)
        .await
        .unwrap();
    for (id, ts) in [(1, 10), (2, 20), (3, 20)] {
        sqlx::query("INSERT INTO events (id, ts) VALUES (?, ?)")
            .bind(id)
            .bind(ts)
            .execute(&pool)
            .await
            .unwrap();
    }

    let config = SqlxConfig {
        url,
        table: "events".to_string(),
        cursor_column: Some("ts".to_string()),
        source_metadata: true,
        ..Default::default()
    };
    let mut reader = SqlxCursorReader::new(&config).await.unwrap();

    let err = reader.receive_batch(10).await.unwrap_err();
    assert!(
        matches!(err, ConsumerError::Permanent(_)),
        "expected ConsumerError::Permanent, got {err:?}"
    );
    assert!(err.to_string().contains("unique"), "got: {err}");
}

/// A text cursor orders rows fine for paging but has no contiguous numeric position, so it
/// cannot name an object range.
#[tokio::test]
async fn test_sqlx_cursor_reader_rejects_text_cursor_for_source_metadata() {
    sqlx::any::install_default_drivers();
    let dir = tempdir().unwrap();
    let path = dir.path().join("text_meta.db");
    let url = sqlite_url(&path);
    drop(tokio::fs::File::create(&path).await.unwrap());
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE events (k TEXT PRIMARY KEY, v INTEGER)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO events (k, v) VALUES ('a', 1)")
        .execute(&pool)
        .await
        .unwrap();

    let config = SqlxConfig {
        url,
        table: "events".to_string(),
        cursor_column: Some("k".to_string()),
        source_metadata: true,
        ..Default::default()
    };
    let mut reader = SqlxCursorReader::new(&config).await.unwrap();

    let err = reader.receive_batch(10).await.unwrap_err();
    assert!(
        matches!(err, ConsumerError::Permanent(_)),
        "expected ConsumerError::Permanent, got {err:?}"
    );
    assert!(err.to_string().contains("integer"), "got: {err}");
}

#[tokio::test]
async fn lookup_query_answers_with_the_first_row() {
    let (_dir, url) = setup_db_file().await;
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE users (id TEXT, name TEXT, age INTEGER)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users VALUES ('u1', 'Ada', 36)")
        .execute(&pool)
        .await
        .unwrap();

    let config = SqlxConfig {
        url: url.clone(),
        table: "users".to_string(),
        lookup_query: Some("SELECT name, age FROM users WHERE id = ${payload:user_id}".into()),
        ..Default::default()
    };
    let publisher = SqlxPublisher::new(&config).await.unwrap();
    let ask =
        |id: &str| CanonicalMessage::new(format!(r#"{{"user_id":"{id}"}}"#).into_bytes(), None);

    let result = publisher
        .send_batch(vec![ask("u1"), ask("nobody")])
        .await
        .unwrap();
    let SentBatch::Partial { responses, failed } = result else {
        panic!("lookup_query must answer with responses");
    };
    assert!(failed.is_empty());
    let responses = responses.unwrap();
    let hit: serde_json::Value = serde_json::from_slice(&responses[0].payload).unwrap();
    assert_eq!(hit, serde_json::json!({"name": "Ada", "age": 36}));
    assert_eq!(responses[0].get_metadata("sqlx.found"), Some("true"));
    assert!(responses[1].payload.is_empty());
    assert_eq!(responses[1].get_metadata("sqlx.found"), Some("false"));

    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1, "a lookup must write nothing");
}

#[tokio::test]
async fn an_in_lookup_query_answers_a_batch_in_one_query() {
    let (_dir, url) = setup_db_file().await;
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE users (id INTEGER, name TEXT)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users VALUES (1, 'Ada'), (2, 'Bob')")
        .execute(&pool)
        .await
        .unwrap();

    let config = SqlxConfig {
        url,
        table: "users".to_string(),
        lookup_query: Some(
            "SELECT u.id, name FROM users u WHERE u.id IN (${payload:user_id})".into(),
        ),
        ..Default::default()
    };
    let publisher = SqlxPublisher::new(&config).await.unwrap();
    let ask = |id: serde_json::Value| {
        CanonicalMessage::new(
            serde_json::json!({ "user_id": id })
                .to_string()
                .into_bytes(),
            None,
        )
    };
    let answers = publisher
        .lookup_batch(&[
            ask(2.into()),
            ask(9.into()),
            ask(1.into()),
            ask(2.into()),
            ask(serde_json::Value::Null),
        ])
        .await
        .expect("an IN query batches")
        .unwrap();
    let name = |i: usize| answers[i].as_ref().map(|r| r["name"].clone());
    assert_eq!(name(0), Some("Bob".into()));
    assert_eq!(name(1), None);
    assert_eq!(name(2), Some("Ada".into()));
    assert_eq!(name(3), Some("Bob".into()));
    assert_eq!(name(4), None);

    let single = publisher.send(ask(1.into())).await.unwrap();
    let Sent::Response(single) = single else {
        panic!("a lookup answers with a response");
    };
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&single.payload).unwrap(),
        serde_json::json!({"id": 1, "name": "Ada"})
    );
    assert_eq!(single.get_metadata("sqlx.found"), Some("true"));
}

#[tokio::test]
async fn lookup_result_all_answers_with_every_row() {
    let (_dir, url) = setup_db_file().await;
    let pool = AnyPool::connect(&url).await.unwrap();
    for sql in [
        "CREATE TABLE orders (id INTEGER, customer TEXT)",
        "INSERT INTO orders VALUES (1, 'a'), (2, 'b'), (3, 'a')",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    let a = r#"[{"customer":"a","id":1},{"customer":"a","id":3}]"#;
    let b = r#"[{"customer":"b","id":2}]"#;
    for condition in ["= %{payload:c}", "IN (%{payload:c})"] {
        let config = SqlxConfig::new(url.clone(), "orders")
            .with_lookup_query(format!(
                "SELECT customer, id FROM orders WHERE customer {condition} ORDER BY id"
            ))
            .with_lookup_result(LookupResult::All);
        let publisher = SqlxPublisher::new(&config).await.unwrap();
        let ask = |c: &str| CanonicalMessage::from_json(serde_json::json!({ "c": c })).unwrap();

        let batch = vec![ask("a"), ask("none"), ask("b"), ask("a")];
        let sent = publisher.send_batch(batch).await.unwrap();
        let SentBatch::Partial { responses, failed } = sent else {
            panic!("a lookup answers with responses");
        };
        assert!(failed.is_empty());
        let answers: Vec<_> = (responses.iter().flatten())
            .map(|r| (r.get_payload_str(), r.get_metadata("sqlx.found").unwrap()))
            .collect();
        assert_eq!(
            answers,
            [
                (a.into(), "true"),
                ("[]".into(), "false"),
                (b.into(), "true"),
                (a.into(), "true")
            ],
            "{condition}"
        );
        let Sent::Response(single) = publisher.send(ask("a")).await.unwrap() else {
            panic!("a lookup answers with a response");
        };
        assert_eq!(single.get_payload_str(), a, "{condition}");
    }

    let config = SqlxConfig::new(url, "orders").with_lookup_result(LookupResult::All);
    let error = SqlxPublisher::new(&config).await.err().unwrap();
    assert!(error.to_string().contains("lookup_query"), "{error}");
}

#[tokio::test]
async fn a_row_matched_by_two_lookup_chunks_is_collected_once() {
    let (_dir, url) = setup_db_file().await;
    let pool = AnyPool::connect(&url).await.unwrap();
    for sql in [
        "CREATE TABLE orders (id INTEGER, customer TEXT COLLATE NOCASE)",
        "INSERT INTO orders VALUES (1, 'a'), (1, 'a')",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    let config = SqlxConfig::new(url, "orders")
        .with_lookup_query("SELECT customer, id FROM orders WHERE customer IN (%{payload:c})")
        .with_lookup_result(LookupResult::All);
    let publisher = SqlxPublisher::new(&config).await.unwrap();
    let ask = |c: &str| CanonicalMessage::from_json(serde_json::json!({ "c": c })).unwrap();
    // `A` and `a` land in different chunks, and both queries return the rows of `a`.
    let mut requests = vec![ask("A")];
    requests.extend((1..lookup_batch::MAX_KEYS_PER_QUERY).map(|i| ask(&format!("k{i}"))));
    requests.push(ask("a"));
    let answers = publisher.lookup_batch(&requests).await.unwrap().unwrap();
    assert_eq!(answers[0], Some(serde_json::json!([])));
    let row = serde_json::json!({"customer": "a", "id": 1});
    assert_eq!(answers.last(), Some(&Some(serde_json::json!([row, row]))));
}

/// The first chunk's write returns the row of a key in the second one, which then finds none.
#[tokio::test]
async fn a_row_written_by_another_lookup_chunk_is_not_lost() {
    let (_dir, url) = setup_db_file().await;
    let pool = AnyPool::connect(&url).await.unwrap();
    for sql in [
        "CREATE TABLE orders (id INTEGER, customer TEXT COLLATE NOCASE)",
        "INSERT INTO orders VALUES (1, 'a')",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    let config = SqlxConfig::new(url, "orders").with_lookup_query(
        "DELETE FROM orders WHERE customer IN (%{payload:c}) RETURNING customer, id",
    );
    let publisher = SqlxPublisher::new(&config).await.unwrap();
    let ask = |c: &str| CanonicalMessage::from_json(serde_json::json!({ "c": c })).unwrap();
    let mut requests = vec![ask("A")];
    requests.extend((1..lookup_batch::MAX_KEYS_PER_QUERY).map(|i| ask(&format!("k{i}"))));
    requests.push(ask("a"));
    let answers = publisher.lookup_batch(&requests).await.unwrap().unwrap();
    let row = serde_json::json!({"customer": "a", "id": 1});
    assert_eq!(answers.last(), Some(&Some(row)));
}

#[tokio::test]
async fn lookup_result_all_collects_the_rows_a_writing_lookup_returns() {
    let (_dir, url) = setup_db_file().await;
    let pool = AnyPool::connect(&url).await.unwrap();
    for sql in [
        "CREATE TABLE orders (id INTEGER, customer TEXT)",
        "INSERT INTO orders VALUES (1, 'a'), (2, 'b'), (3, 'a')",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    let config = SqlxConfig::new(url, "orders")
        .with_lookup_query("DELETE FROM orders WHERE customer = %{payload:c} RETURNING id")
        .with_lookup_result(LookupResult::All);
    let publisher = SqlxPublisher::new(&config).await.unwrap();
    let ask = |c: &str| CanonicalMessage::from_json(serde_json::json!({ "c": c })).unwrap();
    let answers = publisher
        .lookup_batch(&[ask("a"), ask("a"), ask("b")])
        .await;
    assert_eq!(
        answers.unwrap().unwrap(),
        [
            Some(serde_json::json!([{"id": 1}, {"id": 3}])),
            Some(serde_json::json!([])),
            Some(serde_json::json!([{"id": 2}]))
        ]
    );
}

#[tokio::test]
async fn send_batch_answers_an_in_lookup_with_one_query() {
    let (_dir, url) = setup_db_file().await;
    let pool = AnyPool::connect(&url).await.unwrap();
    for sql in [
        "CREATE TABLE users (id INTEGER)",
        "INSERT INTO users VALUES (1), (2)",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    // `random()` differs between two queries, so equal answers came from the same one.
    let config = SqlxConfig::new(url, "users")
        .with_lookup_query("SELECT id, random() AS r FROM users WHERE id IN (%{payload:id})");
    let publisher = SqlxPublisher::new(&config).await.unwrap();
    let ask = |id: i64| CanonicalMessage::from_json(serde_json::json!({ "id": id })).unwrap();
    let sent = publisher.send_batch(vec![ask(1), ask(9), ask(1)]).await;
    let SentBatch::Partial { responses, failed } = sent.unwrap() else {
        panic!("a lookup answers with responses");
    };
    let responses = responses.unwrap();
    assert!(failed.is_empty() && responses.len() == 3);
    assert_eq!(responses[0].payload, responses[2].payload);
    assert!(responses[1].payload.is_empty());
    assert_eq!(responses[1].get_metadata("sqlx.found"), Some("false"));
}

#[test]
fn lookup_writes_detects_modifying_statements() {
    assert!(lookup_writes(
        "INSERT INTO v (k) VALUES (${payload:k}) ON CONFLICT (k) DO UPDATE SET c = v.c + 1 RETURNING c"
    ));
    assert!(lookup_writes(
        "with d as (delete from t returning *) select * from d"
    ));
    assert!(!lookup_writes(
        "SELECT name, updated_at FROM users WHERE id = ${payload:user_id}"
    ));
    assert!(lookup_writes(
        "REPLACE INTO v (k, c) VALUES (${payload:k}, 1)"
    ));
    assert!(lookup_writes("replace v values (${payload:k}, 1)"));
    assert!(!lookup_writes(
        "SELECT replace(name, '-', '') AS name FROM users WHERE id = ${payload:user_id}"
    ));
}

const COUNTER_UPSERT: &str = "INSERT INTO counters (k, c) VALUES (${payload:k}, ${payload:n}) \
     ON CONFLICT (k) DO UPDATE SET c = counters.c + ${payload:n} RETURNING k, c";

async fn counter_table(url: &str) {
    let pool = AnyPool::connect(url).await.unwrap();
    sqlx::query("CREATE TABLE counters (k TEXT PRIMARY KEY, c INTEGER CHECK (c < 100))")
        .execute(&pool)
        .await
        .unwrap();
}

fn counter_msg(k: &str, n: i64) -> CanonicalMessage {
    CanonicalMessage::new(format!(r#"{{"k":"{k}","n":{n}}}"#).into_bytes(), None)
}

#[tokio::test]
async fn writing_lookup_runs_a_sqlite_batch_in_order_and_redoes_a_rejected_one_one_by_one() {
    let (_dir, url) = setup_db_file().await;
    counter_table(&url).await;
    let config = SqlxConfig {
        url: url.clone(),
        table: "counters".to_string(),
        lookup_query: Some(COUNTER_UPSERT.into()),
        ..Default::default()
    };
    let publisher = SqlxPublisher::new(&config).await.unwrap();
    let count = |a: &Option<serde_json::Value>| a.as_ref().unwrap()["c"].as_i64().unwrap();
    let batch = [
        counter_msg("a", 1),
        counter_msg("a", 1),
        counter_msg("b", 5),
        counter_msg("a", 1),
    ];
    let answers = publisher.lookup_batch(&batch).await.unwrap().unwrap();
    let counts: Vec<i64> = answers.iter().map(count).collect();
    assert_eq!(counts, vec![1, 2, 5, 3]);

    // The CHECK rolls the batch back; the redo answers only the rejected message not found.
    let rejected = [
        counter_msg("a", 1),
        counter_msg("a", 500),
        counter_msg("b", 1),
    ];
    let answers = publisher.lookup_batch(&rejected).await.unwrap().unwrap();
    assert_eq!(
        answers[1], None,
        "the rejected message is answered as not found"
    );
    assert_eq!((count(&answers[0]), count(&answers[2])), (4, 6));
}

#[tokio::test]
async fn read_only_lookup_runs_per_message() {
    let (_dir, url) = setup_db_file().await;
    let config = SqlxConfig {
        url: url.clone(),
        table: "users".to_string(),
        lookup_query: Some("SELECT id FROM users WHERE id = ${payload:id}".into()),
        ..Default::default()
    };
    let publisher = SqlxPublisher::new(&config).await.unwrap();
    let batch = [
        CanonicalMessage::new(br#"{"id":1}"#.to_vec(), None),
        CanonicalMessage::new(br#"{"id":2}"#.to_vec(), None),
    ];
    assert!(publisher.lookup_batch(&batch).await.is_none());
}

#[test]
fn pg_batch_function_casts_each_token_and_quotes_safely() {
    let (create, name) = pg_batch_function(
        "SELECT '$mqb0$' AS t WHERE k = ${payload:k} AND n = ${payload:n} OR ${payload:z};\n",
        &["text", "int8", "null"],
    )
    .unwrap();
    assert!(name.starts_with("mqb_lookup_"));
    assert!(create.starts_with(&format!("CREATE OR REPLACE FUNCTION pg_temp.{name}(")));
    assert!(create.contains(
        "k = (mqb_args->(mqb_i-1)->>0)::text AND n = (mqb_args->(mqb_i-1)->>1)::int8 OR NULL) \
         SELECT"
    ));
    assert!(create.contains(" AS $mqb1$ ") && create.ends_with("END $mqb1$"));
    let lock = |create: &str| {
        create
            .split("PERFORM ")
            .nth(1)
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string()
    };
    assert!(lock(&create).starts_with(&format!("pg_advisory_xact_lock({PG_BATCH_LOCK_CLASS}, ")));
    let (other_create, other) = pg_batch_function("SELECT ${payload:k}", &["int8"]).unwrap();
    assert_ne!(name, other);
    assert_ne!(lock(&create), lock(&other_create), "a lock per query");
}

#[test]
fn pg_batch_args_types_each_token_across_the_batch() {
    let sources = [
        ColumnSource::Payload("k".into()),
        ColumnSource::Payload("n".into()),
        ColumnSource::Payload("z".into()),
    ];
    let msg = |json: &str| CanonicalMessage::new(json.as_bytes().to_vec(), None);
    let (a, b) = (msg(r#"{"k":"a","n":1}"#), msg(r#"{"k":"b","n":null}"#));
    let (types, args) = pg_batch_args(&[&a, &b], &sources).unwrap();
    assert_eq!(types, vec!["text", "int8", "null"]);
    assert_eq!(args, r#"[["a",1,null],["b",null,null]]"#);
    let mixed = msg(r#"{"k":"c","n":"x"}"#);
    assert!(pg_batch_args(&[&a, &mixed], &sources).is_none());
    assert!(pg_batch_args(&[&msg(r#"{"k":"a\u0000"}"#)], &sources).is_none());
}

// Live: the batch function answers exactly as one query per message would.
// MQB_PG_TEST_URL=postgres://postgres:pw@localhost:55432/t cargo test --features sqlx \
//   --lib writing_lookup_postgres -- --ignored --nocapture
#[tokio::test]
#[ignore]
async fn writing_lookup_postgres_runs_a_batch_as_one_function_call() {
    let Ok(url) = std::env::var("MQB_PG_TEST_URL") else {
        eprintln!("MQB_PG_TEST_URL not set; skipping");
        return;
    };
    sqlx::any::install_default_drivers();
    let pool = AnyPool::connect(&url).await.unwrap();
    for sql in [
        "DROP TABLE IF EXISTS counters_pg",
        "CREATE TABLE counters_pg (k TEXT PRIMARY KEY, c INTEGER CHECK (c < 100))",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    let upsert = "INSERT INTO counters_pg (k, c) VALUES (${payload:k}, ${payload:n}) \
         ON CONFLICT (k) DO UPDATE SET c = counters_pg.c + ${payload:n} RETURNING k, c";
    let config = |query: &str| SqlxConfig {
        url: url.clone(),
        table: "counters_pg".to_string(),
        lookup_query: Some(query.into()),
        ..Default::default()
    };
    let count = |a: &Option<serde_json::Value>| a.as_ref().unwrap()["c"].as_i64().unwrap();
    let batched = SqlxPublisher::new(&config(upsert)).await.unwrap();
    let batch = [
        counter_msg("b", 5),
        counter_msg("a", 1),
        counter_msg("a", 1),
        counter_msg("a", 1),
    ];
    let answers = batched.lookup_batch(&batch).await.unwrap().unwrap();
    let counts: Vec<i64> = answers.iter().map(count).collect();
    assert_eq!(counts, vec![5, 1, 2, 3]);
    assert_eq!(answers[0].as_ref().unwrap()["k"], "b");

    // Every returned row, from the batch function and from a batched read.
    let touch = "UPDATE counters_pg SET c = c WHERE c >= ${payload:n} RETURNING k";
    let read = "SELECT k, c FROM counters_pg WHERE k IN (${payload:k})";
    for (query, expected) in [(touch, [2, 0]), (read, [1, 0])] {
        let all = config(query).with_lookup_result(LookupResult::All);
        let all = SqlxPublisher::new(&all).await.unwrap();
        let batch = [counter_msg("a", 1), counter_msg("none", 50)];
        let answers = all.lookup_batch(&batch).await.unwrap().unwrap();
        let rows: Vec<usize> = (answers.iter().flatten())
            .map(|a| a.as_array().unwrap().len())
            .collect();
        assert_eq!(rows, expected, "{query}");
    }

    // The CHECK rolls the call back; the redo answers only the rejected message not found.
    let rejected = [
        counter_msg("a", 1),
        counter_msg("a", 500),
        counter_msg("b", 1),
    ];
    let answers = batched.lookup_batch(&rejected).await.unwrap().unwrap();
    assert_eq!(answers[1], None);
    assert_eq!((count(&answers[0]), count(&answers[2])), (4, 6));

    // `abs(text)` does not exist: that message's own error, which leaves batching on.
    let abs =
        "UPDATE counters_pg SET c = c + abs(${payload:n}) WHERE k = ${payload:k} RETURNING k, c";
    let typed = SqlxPublisher::new(&config(abs)).await.unwrap();
    let mistyped = CanonicalMessage::new(br#"{"k":"a","n":"x"}"#.to_vec(), None);
    let answers = typed
        .lookup_batch(&[counter_msg("a", 1), mistyped])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answers[1], None);
    assert_eq!(count(&answers[0]), 5);
    assert!(typed.pg_batch_active().is_some());

    // A single message takes the function too, on a connection that may not have it yet.
    let Sent::Response(one) = batched.send(counter_msg("c", 7)).await.unwrap() else {
        panic!("a lookup answers");
    };
    assert_eq!(one.get_metadata(FOUND_KEY).unwrap(), "true");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&one.payload).unwrap(),
        serde_json::json!({"k": "c", "c": 7})
    );

    // A data-modifying WITH cannot nest inside the function: it runs per message instead.
    let nested = "WITH ins AS (INSERT INTO counters_pg (k, c) VALUES (${payload:k}, ${payload:n}) \
         ON CONFLICT (k) DO UPDATE SET c = counters_pg.c + ${payload:n} RETURNING k, c) \
         SELECT k, c FROM ins";
    let fallback = SqlxPublisher::new(&config(nested)).await.unwrap();
    assert!(
        fallback
            .lookup_batch(&[counter_msg("a", 1), counter_msg("a", 1)])
            .await
            .is_none()
    );
    assert!(fallback.pg_batch_active().is_none());
    let Sent::Response(one) = fallback.send(counter_msg("a", 1)).await.unwrap() else {
        panic!("a lookup answers");
    };
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&one.payload).unwrap()["c"],
        6
    );

    // Batches locking the same rows in opposite order would deadlock without the advisory lock.
    let forward: Vec<_> = (0..20).map(|i| counter_msg(&format!("d{i}"), 1)).collect();
    let backward: Vec<_> = forward.iter().rev().cloned().collect();
    let runs = (0..16).map(|i| batched.lookup_batch(if i % 2 == 0 { &forward } else { &backward }));
    for answers in futures::future::join_all(runs).await {
        assert!(answers.unwrap().unwrap().iter().all(Option::is_some));
    }
    let row = sqlx::query("SELECT c FROM counters_pg WHERE k = 'd0'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(sqlx::Row::get::<i32, _>(&row, 0), 16);
    sqlx::query("DROP TABLE counters_pg")
        .execute(&pool)
        .await
        .unwrap();
}

#[test]
fn deadlock_and_serialization_failures_are_retryable() {
    for code in ["40P01", "40001"] {
        assert!(!is_deterministic_sqlstate(code), "{code}");
    }
}

#[test]
fn sqlite_sink_url_gets_create_mode_only_for_a_missing_file() {
    let dir = tempdir().unwrap();
    let missing = format!("sqlite://{}", dir.path().join("new.db").display());
    assert_eq!(
        sqlite_url_creating_missing_file(&missing),
        Some(format!("{missing}?mode=rwc"))
    );
    assert_eq!(
        sqlite_url_creating_missing_file(&format!("{missing}?cache=shared")),
        Some(format!("{missing}?cache=shared&mode=rwc"))
    );
    assert_eq!(
        sqlite_url_creating_missing_file(&format!("{missing}?mode=ro")),
        None
    );
    assert_eq!(sqlite_url_creating_missing_file("sqlite::memory:"), None);
    assert_eq!(
        sqlite_url_creating_missing_file("postgres://localhost/db"),
        None
    );

    let existing = dir.path().join("old.db");
    std::fs::write(&existing, b"").unwrap();
    assert_eq!(
        sqlite_url_creating_missing_file(&format!("sqlite://{}", existing.display())),
        None
    );
}

#[test]
fn rfc3339_projection_applies_to_postgres_timestamps_only() {
    use crate::models::SqlTimestamps::{Rfc3339, Text};
    let at = pg_rfc3339("PostgreSQL", "timestamptz", "\"at\"", Rfc3339).unwrap();
    assert!(at.starts_with("to_char(\"at\" AT TIME ZONE 'UTC'") && at.ends_with("AS \"at\""));
    assert!(pg_rfc3339("PostgreSQL", "timestamp", "\"at\"", Rfc3339).is_some());
    assert!(pg_rfc3339("PostgreSQL", "timestamptz", "\"at\"", Text).is_none());
    assert!(pg_rfc3339("PostgreSQL", "numeric", "\"n\"", Rfc3339).is_none());
    assert!(pg_rfc3339("MySQL", "timestamp", "`at`", Rfc3339).is_none());
}

async fn auto_columns_publisher(key: Option<&str>) -> (tempfile::TempDir, AnyPool, SqlxPublisher) {
    let (dir, url) = setup_db_file().await;
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, qty INTEGER DEFAULT 7, extra TEXT)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let config = SqlxConfig {
        url,
        table: "t".to_string(),
        columns: Some(crate::models::SqlColumns::Auto),
        key: key.map(str::to_string),
        ..Default::default()
    };
    let publisher = SqlxPublisher::new(&config).await.unwrap();
    (dir, pool, publisher)
}

fn json_message(body: &str) -> CanonicalMessage {
    CanonicalMessage::new(body.as_bytes().to_vec(), None)
}

async fn auto_rows(pool: &AnyPool) -> Vec<(i64, Option<String>, Option<i64>, Option<String>)> {
    sqlx::query("SELECT id, name, qty, extra FROM t ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get("id"), r.get("name"), r.get("qty"), r.get("extra")))
        .collect()
}

#[tokio::test]
async fn auto_columns_writes_fields_by_name_and_keeps_defaults() {
    let (_dir, pool, publisher) = auto_columns_publisher(None).await;
    let sent = publisher
        .send_batch(vec![
            json_message(r#"{"id":1,"name":"a","unknown":true}"#),
            json_message(r#"{"id":2,"NAME":"b","qty":3,"extra":{"k":[1,2]}}"#),
            json_message(r#"{"id":3,"name":null}"#),
        ])
        .await
        .unwrap();
    assert!(matches!(sent, SentBatch::Ack));
    assert_eq!(
        auto_rows(&pool).await,
        vec![
            (1, Some("a".to_string()), Some(7), None),
            (
                2,
                Some("b".to_string()),
                Some(3),
                Some(r#"{"k":[1,2]}"#.to_string())
            ),
            (3, None, Some(7), None),
        ]
    );
}

#[tokio::test]
async fn auto_columns_key_updates_only_the_named_columns() {
    let (_dir, pool, publisher) = auto_columns_publisher(Some("id")).await;
    publisher
        .send_batch(vec![
            json_message(r#"{"id":1,"name":"a","qty":1}"#),
            json_message(r#"{"id":2,"name":"b","qty":2}"#),
        ])
        .await
        .unwrap();
    // A rerun, a partial update, a repeated key and a key-only record.
    publisher
        .send_batch(vec![
            json_message(r#"{"id":1,"name":"a","qty":1}"#),
            json_message(r#"{"id":2,"name":"b2"}"#),
            json_message(r#"{"id":2,"name":"b3"}"#),
            json_message(r#"{"id":1}"#),
        ])
        .await
        .unwrap();
    publisher
        .send(json_message(r#"{"id":3,"name":"c"}"#))
        .await
        .unwrap();
    assert_eq!(
        auto_rows(&pool).await,
        vec![
            (1, Some("a".to_string()), Some(1), None),
            (2, Some("b3".to_string()), Some(2), None),
            (3, Some("c".to_string()), Some(7), None),
        ]
    );
}

#[tokio::test]
async fn auto_columns_collects_unmapped_fields_in_the_extra_column() {
    let (_dir, url) = setup_db_file().await;
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, qty INTEGER, extra TEXT)")
        .execute(&pool)
        .await
        .unwrap();
    let config = SqlxConfig {
        url,
        table: "t".to_string(),
        columns: Some(crate::models::SqlColumns::Auto),
        key: Some("id".to_string()),
        extra_column: Some("extra".to_string()),
        ..Default::default()
    };
    let publisher = SqlxPublisher::new(&config).await.unwrap();
    publisher
        .send_batch(vec![
            json_message(r#"{"id":1,"name":"a","color":"red","tags":[1,2]}"#),
            json_message(r#"{"id":2,"name":"b"}"#),
            json_message(r#"{"id":3,"color":"blue"}"#),
        ])
        .await
        .unwrap();
    assert_eq!(
        auto_rows(&pool).await,
        vec![
            (
                1,
                Some("a".to_string()),
                None,
                Some(r#"{"color":"red","tags":[1,2]}"#.to_string())
            ),
            (2, Some("b".to_string()), None, None),
            (3, None, None, Some(r#"{"color":"blue"}"#.to_string())),
        ]
    );
}

#[tokio::test]
async fn auto_columns_prefers_the_exact_name_and_merges_into_a_filled_extra_column() {
    let (_dir, url) = setup_db_file().await;
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, qty INTEGER, extra TEXT)")
        .execute(&pool)
        .await
        .unwrap();
    let config = SqlxConfig {
        url,
        table: "t".to_string(),
        columns: Some(crate::models::SqlColumns::Auto),
        extra_column: Some("extra".to_string()),
        ..Default::default()
    };
    let publisher = SqlxPublisher::new(&config).await.unwrap();
    let sent = publisher
        .send_batch(vec![
            json_message(r#"{"id":1,"NAME":"loose","name":"exact"}"#),
            json_message(r#"{"id":2,"name":"exact","Name":"loose"}"#),
            json_message(r#"{"id":3,"extra":{"a":1,"color":"own"},"color":"red","size":2}"#),
            json_message(r#"{"id":4,"name":"nul","note":"a\u0000b"}"#),
            json_message(r#"{"id":5,"extra":"{\"a\":1}","size":2}"#),
            json_message(r#"{"id":6,"extra":null,"size":2}"#),
        ])
        .await
        .unwrap();
    let SentBatch::Partial { failed, .. } = sent else {
        panic!("the record with a NUL in a collected field is rejected");
    };
    assert_eq!(failed.len(), 1);
    assert_eq!(
        auto_rows(&pool).await,
        vec![
            (
                1,
                Some("exact".to_string()),
                None,
                Some(r#"{"NAME":"loose"}"#.to_string())
            ),
            (
                2,
                Some("exact".to_string()),
                None,
                Some(r#"{"Name":"loose"}"#.to_string())
            ),
            (
                3,
                None,
                None,
                Some(r#"{"a":1,"color":"own","size":2}"#.to_string())
            ),
            (5, None, None, Some(r#"{"a":1,"size":2}"#.to_string())),
            (6, None, None, Some(r#"{"size":2}"#.to_string())),
        ]
    );
}

#[tokio::test]
async fn auto_columns_fails_only_the_record_it_cannot_map() {
    let (_dir, pool, publisher) = auto_columns_publisher(None).await;
    let sent = publisher
        .send_batch(vec![
            json_message(r#"{"id":1,"name":"a"}"#),
            json_message("not json"),
            json_message(r#"{"other":1}"#),
        ])
        .await
        .unwrap();
    let SentBatch::Partial { failed, .. } = sent else {
        panic!("expected two failed records");
    };
    assert_eq!(failed.len(), 2);
    assert!(
        failed
            .iter()
            .all(|(_, e)| matches!(e, PublisherError::NonRetryable(_)))
    );
    assert!(
        failed[1]
            .1
            .to_string()
            .contains("columns: id, name, qty, extra")
    );
    assert_eq!(auto_rows(&pool).await.len(), 1);
}

#[tokio::test]
async fn auto_columns_splits_a_batch_over_the_bind_limit() {
    let (_dir, pool, publisher) = auto_columns_publisher(None).await;
    let messages = (0..20_000)
        .map(|i| json_message(&format!(r#"{{"id":{i},"name":"n{i}"}}"#)))
        .collect();
    publisher.send_batch(messages).await.unwrap();
    assert_eq!(auto_rows(&pool).await.len(), 20_000);
}

#[tokio::test]
async fn auto_columns_rejects_a_config_it_cannot_serve() {
    let (_dir, url) = setup_db_file().await;
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE t (id INTEGER PRIMARY KEY)")
        .execute(&pool)
        .await
        .unwrap();
    let base = SqlxConfig {
        url,
        table: "t".to_string(),
        columns: Some(crate::models::SqlColumns::Auto),
        ..Default::default()
    };
    let error = |config: SqlxConfig| async move {
        match SqlxPublisher::new(&config).await {
            Ok(_) => panic!("config was accepted"),
            Err(e) => format!("{e:#}"),
        }
    };
    let missing = SqlxConfig {
        table: "nope".to_string(),
        ..base.clone()
    };
    assert!(error(missing).await.contains("table 'nope' does not exist"));
    let bad_key = SqlxConfig {
        key: Some("sku".to_string()),
        ..base.clone()
    };
    assert!(
        error(bad_key)
            .await
            .contains("`key` column 'sku' is not a column")
    );
    let both = SqlxConfig {
        insert_query: Some("INSERT INTO t (id) VALUES (?)".to_string()),
        ..base.clone()
    };
    assert!(error(both).await.contains("set only one"));
    let key_only = SqlxConfig {
        columns: None,
        key: Some("id".to_string()),
        ..base
    };
    assert!(
        error(key_only)
            .await
            .contains("`key` needs `columns: auto`")
    );
}

#[tokio::test]
async fn a_rejected_row_fails_only_its_own_message() {
    let (_dir, url) = setup_db_file().await;
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE t (a TEXT PRIMARY KEY, b INTEGER NOT NULL)")
        .execute(&pool)
        .await
        .unwrap();
    let config = SqlxConfig {
        url: url.clone(),
        table: "t".to_string(),
        insert_query: Some("INSERT INTO t (a, b) VALUES (${payload:a}, ${payload:b})".to_string()),
        ..Default::default()
    };
    let publisher = SqlxPublisher::new(&config).await.unwrap();

    let rejected = json_message(r#"{"a":"y"}"#);
    let rejected_id = rejected.message_id;
    let sent = publisher
        .send_batch(vec![
            json_message(r#"{"a":"x","b":1}"#),
            rejected,
            json_message(r#"{"a":"z","b":3}"#),
        ])
        .await
        .unwrap();
    let SentBatch::Partial { failed, .. } = sent else {
        panic!("expected one failed message");
    };
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].0.message_id, rejected_id);
    assert!(matches!(failed[0].1, PublisherError::NonRetryable(_)));
    let written: Vec<String> = sqlx::query("SELECT a FROM t ORDER BY a")
        .fetch_all(&pool)
        .await
        .unwrap()
        .iter()
        .map(|r| r.get("a"))
        .collect();
    assert_eq!(written, ["x", "z"]);
}

#[tokio::test]
async fn auto_columns_fails_only_the_record_the_table_rejects() {
    let (_dir, pool, publisher) = auto_columns_publisher(None).await;
    let sent = publisher
        .send_batch(vec![
            json_message(r#"{"id":1,"name":"a"}"#),
            json_message(r#"{"id":1,"name":"again"}"#),
            json_message(r#"{"id":2,"name":"b"}"#),
        ])
        .await
        .unwrap();
    let SentBatch::Partial { failed, .. } = sent else {
        panic!("expected one failed record");
    };
    assert_eq!(failed.len(), 1);
    let names: Vec<Option<String>> = auto_rows(&pool).await.into_iter().map(|r| r.1).collect();
    assert_eq!(names, [Some("a".to_string()), Some("b".to_string())]);
}

#[tokio::test]
async fn a_later_ack_does_not_move_the_cursor_past_a_nacked_row() {
    let (_dir, url, _pool) = setup_arbitrary_table(6).await;
    let config = SqlxConfig {
        url: url.clone(),
        table: "orders".to_string(),
        cursor_column: Some("id".to_string()),
        cursor_id: Some("copy-1".to_string()),
        ..Default::default()
    };
    let first_id = |batch: &crate::traits::ReceivedBatch| {
        serde_json::from_slice::<serde_json::Value>(&batch.messages[0].payload).unwrap()["id"]
            .as_i64()
            .unwrap()
    };

    let mut reader = SqlxCursorReader::new(&config).await.unwrap();
    let first = reader.receive_batch(2).await.unwrap();
    let second = reader.receive_batch(2).await.unwrap();
    // A third batch read before the nack is known must not hide it either.
    let third = reader.receive_batch(2).await.unwrap();
    (first.commit)(vec![MessageDisposition::Ack, MessageDisposition::Nack])
        .await
        .unwrap();
    (second.commit)(vec![MessageDisposition::Ack; 2])
        .await
        .unwrap();
    (third.commit)(vec![MessageDisposition::Ack; 2])
        .await
        .unwrap();

    let again = reader.receive_batch(2).await.unwrap();
    assert_eq!(first_id(&again), 2, "the nacked row is read again");

    let mut restarted = SqlxCursorReader::new(&config).await.unwrap();
    let resumed = restarted.receive_batch(2).await.unwrap();
    assert_eq!(first_id(&resumed), 2, "the checkpoint stops before it");
}

fn cursor_ids(batch: &crate::traits::ReceivedBatch) -> Vec<i64> {
    let id = |m: &CanonicalMessage| {
        serde_json::from_slice::<serde_json::Value>(&m.payload).unwrap()["id"]
            .as_i64()
            .unwrap()
    };
    batch.messages.iter().map(id).collect()
}

/// A worker nacks the later of two open batches first: the earlier one's nack still rewinds.
#[tokio::test]
async fn an_earlier_batch_nacked_after_a_later_one_is_read_again() {
    let (_dir, url, _pool) = setup_arbitrary_table(6).await;
    let config = SqlxConfig {
        url,
        table: "orders".to_string(),
        cursor_column: Some("id".to_string()),
        ..Default::default()
    };
    let mut reader = SqlxCursorReader::new(&config).await.unwrap();
    let first = reader.receive_batch(2).await.unwrap();
    let second = reader.receive_batch(2).await.unwrap();
    (second.commit)(vec![MessageDisposition::Nack; 2])
        .await
        .unwrap();
    (first.commit)(vec![MessageDisposition::Nack; 2])
        .await
        .unwrap();
    let again = reader.receive_batch(4).await.unwrap();
    assert_eq!(cursor_ids(&again), [1, 2, 3, 4]);
}

/// After a nack, the rows read again stop in front of a batch acked behind the nacked one.
#[tokio::test]
async fn rows_read_again_after_a_nack_leave_out_a_batch_settled_behind_it() {
    let (_dir, url, _pool) = setup_arbitrary_table(6).await;
    let config = SqlxConfig {
        url,
        table: "orders".to_string(),
        cursor_column: Some("id".to_string()),
        ..Default::default()
    };
    let mut reader = SqlxCursorReader::new(&config).await.unwrap();
    let first = reader.receive_batch(2).await.unwrap();
    let second = reader.receive_batch(2).await.unwrap();
    let third = reader.receive_batch(2).await.unwrap();
    assert_eq!(cursor_ids(&third), [5, 6]);
    (third.commit)(vec![MessageDisposition::Ack; 2])
        .await
        .unwrap();
    (first.commit)(vec![MessageDisposition::Ack; 2])
        .await
        .unwrap();
    (second.commit)(vec![MessageDisposition::Nack; 2])
        .await
        .unwrap();
    let again = reader.receive_batch(4).await.unwrap();
    assert_eq!(cursor_ids(&again), [3, 4]);
    (again.commit)(vec![MessageDisposition::Ack; 2])
        .await
        .unwrap();
    let rest = reader.receive_batch(4).await.unwrap();
    assert_eq!(cursor_ids(&rest), Vec::<i64>::new(), "5 and 6 were acked");
}

#[tokio::test]
async fn a_batch_dropped_without_a_commit_is_read_again() {
    let (_dir, url, _pool) = setup_arbitrary_table(6).await;
    let config = SqlxConfig {
        url,
        table: "orders".to_string(),
        cursor_column: Some("id".to_string()),
        ..Default::default()
    };
    let mut reader = SqlxCursorReader::new(&config).await.unwrap();
    drop(reader.receive_batch(2).await.unwrap());
    let again = reader.receive_batch(2).await.unwrap();
    let row: serde_json::Value = serde_json::from_slice(&again.messages[0].payload).unwrap();
    assert_eq!(row["id"], 1, "its rows were never settled");
}

fn tls_url(url: &str, tls: crate::models::TlsConfig) -> String {
    let config = SqlxConfig {
        url: url.to_string(),
        tls,
        ..Default::default()
    };
    build_sqlx_url_with_tls(&config).unwrap()
}

#[test]
fn the_tls_block_passes_a_client_certificate_to_mysql() {
    let url = tls_url(
        "mysql://db/app",
        crate::models::TlsConfig {
            required: true,
            ca_file: Some("/ca.pem".to_string()),
            cert_file: Some("/client.pem".to_string()),
            key_file: Some("/client.key".to_string()),
            ..Default::default()
        },
    );
    let pairs: Vec<(String, String)> = url::Url::parse(&url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect();
    assert!(pairs.contains(&("ssl-cert".to_string(), "/client.pem".to_string())));
    assert!(pairs.contains(&("ssl-key".to_string(), "/client.key".to_string())));
}

#[test]
fn mysql_with_a_ca_file_checks_the_host_name_unless_the_url_says_otherwise() {
    let tls = || crate::models::TlsConfig {
        required: true,
        ca_file: Some("/ca.pem".to_string()),
        ..Default::default()
    };
    let modes = |url: &str| -> Vec<String> {
        url::Url::parse(&tls_url(url, tls()))
            .unwrap()
            .query_pairs()
            .filter(|(key, _)| key == "ssl-mode")
            .map(|(_, value)| value.into_owned())
            .collect()
    };
    assert_eq!(modes("mysql://db/app"), ["VERIFY_IDENTITY"]);
    assert_eq!(modes("mysql://db/app?ssl-mode=VERIFY_CA"), ["VERIFY_CA"]);
    assert_eq!(
        modes("mysql://db/app?ssl-mode=PREFERRED"),
        ["PREFERRED", "VERIFY_IDENTITY"]
    );
}

#[test]
fn the_key_password_does_not_reach_the_connection_url() {
    let url = tls_url(
        "postgres://db/app",
        crate::models::TlsConfig {
            required: true,
            cert_file: Some("/client.pem".to_string()),
            key_file: Some("/client.key".to_string()),
            cert_password: Some("hunter2".to_string()),
            ..Default::default()
        },
    );
    assert!(!url.contains("hunter2"), "{url}");
}

async fn load_publisher(url: &str, mode: crate::models::SqlLoadMode, auto: bool) -> SqlxPublisher {
    let config = SqlxConfig {
        url: url.to_string(),
        table: "loaded".to_string(),
        insert_query: (!auto).then(|| "INSERT INTO loaded (v) VALUES (${payload:v})".to_string()),
        columns: auto.then_some(crate::models::SqlColumns::Auto),
        load_mode: Some(mode),
        ..Default::default()
    };
    SqlxPublisher::new(&config).await.unwrap()
}

async fn loaded_rows(pool: &AnyPool) -> Vec<String> {
    sqlx::query("SELECT v FROM loaded ORDER BY v")
        .fetch_all(pool)
        .await
        .unwrap()
        .iter()
        .map(|row| row.get("v"))
        .collect()
}

async fn finish_load(
    publisher: &SqlxPublisher,
    outcome: crate::traits::DisconnectOutcome,
) -> anyhow::Result<()> {
    let hook = publisher
        .on_disconnect_hook()
        .expect("load_mode sets a disconnect hook");
    crate::traits::with_disconnect_outcome(outcome, hook).await
}

fn values(values: &[&str]) -> Vec<CanonicalMessage> {
    values
        .iter()
        .map(|v| CanonicalMessage::new(format!(r#"{{"v":"{v}"}}"#).into_bytes(), None))
        .collect()
}

async fn setup_loaded_table() -> (tempfile::TempDir, String, AnyPool) {
    let (dir, url) = setup_db_file().await;
    let pool = AnyPool::connect(&url).await.unwrap();
    sqlx::query("CREATE TABLE loaded (v TEXT NOT NULL)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO loaded (v) VALUES ('old')")
        .execute(&pool)
        .await
        .unwrap();
    (dir, url, pool)
}

#[tokio::test]
async fn load_mode_commits_only_when_the_route_completes() {
    use crate::models::SqlLoadMode::{AtomicAppend, Replace};
    use crate::traits::DisconnectOutcome::Completed;
    for (mode, auto, committed) in [
        (AtomicAppend, false, vec!["a", "b", "c", "old"]),
        (Replace, true, vec!["a", "b", "c"]),
    ] {
        let (_dir, url, pool) = setup_loaded_table().await;
        let publisher = load_publisher(&url, mode, auto).await;
        publisher.send_batch(values(&["a", "b"])).await.unwrap();
        publisher.send(values(&["c"]).remove(0)).await.unwrap();
        assert_eq!(
            loaded_rows(&pool).await,
            ["old"],
            "{mode:?}: a reader sees the old rows"
        );
        finish_load(&publisher, Completed).await.unwrap();
        assert_eq!(loaded_rows(&pool).await, committed, "{mode:?}");
    }
}

#[tokio::test]
async fn load_mode_rolls_back_a_load_that_did_not_complete() {
    use crate::traits::DisconnectOutcome::{Failed, Stopped};
    for outcome in [Stopped, Failed] {
        let (_dir, url, pool) = setup_loaded_table().await;
        let publisher = load_publisher(&url, crate::models::SqlLoadMode::Replace, false).await;
        publisher.send_batch(values(&["a"])).await.unwrap();
        finish_load(&publisher, outcome).await.unwrap();
        assert_eq!(loaded_rows(&pool).await, ["old"], "{outcome:?}");
    }
}

#[tokio::test]
async fn load_mode_replace_with_an_empty_source_keeps_the_table() {
    let (_dir, url, pool) = setup_loaded_table().await;
    let publisher = load_publisher(&url, crate::models::SqlLoadMode::Replace, false).await;
    publisher.send_batch(Vec::new()).await.unwrap();
    finish_load(&publisher, crate::traits::DisconnectOutcome::Completed)
        .await
        .unwrap();
    assert_eq!(loaded_rows(&pool).await, ["old"]);
}

#[tokio::test]
async fn load_mode_one_rejected_row_fails_the_whole_load() {
    use crate::models::SqlLoadMode::AtomicAppend;
    for auto in [false, true] {
        let (_dir, url, pool) = setup_loaded_table().await;
        let publisher = load_publisher(&url, AtomicAppend, auto).await;
        publisher.send_batch(values(&["a"])).await.unwrap();
        let rejected = CanonicalMessage::new(br#"{"v":null}"#.to_vec(), None);
        let err = publisher.send_batch(vec![rejected]).await.unwrap_err();
        assert!(
            matches!(err, PublisherError::Connection(_)),
            "auto={auto}: {err}"
        );
        assert!(
            publisher.send_batch(values(&["b"])).await.is_err(),
            "auto={auto}"
        );
        let finished = finish_load(&publisher, crate::traits::DisconnectOutcome::Completed).await;
        assert!(
            finished.is_err(),
            "auto={auto}: a completed run must report the rollback"
        );
        assert_eq!(loaded_rows(&pool).await, ["old"], "auto={auto}");
    }
}

#[tokio::test]
async fn load_mode_runs_before_and_after_load_in_its_transaction() {
    use crate::traits::DisconnectOutcome::Completed;
    let hooked = |url: &str, after_load: &str| SqlxConfig {
        url: url.to_string(),
        table: "loaded".to_string(),
        insert_query: Some("INSERT INTO loaded (v) VALUES (${payload:v})".to_string()),
        load_mode: Some(crate::models::SqlLoadMode::Replace),
        before_load: Some("INSERT INTO loaded (v) VALUES ('before')".to_string()),
        after_load: Some(after_load.to_string()),
        ..Default::default()
    };

    let (_dir, url, pool) = setup_loaded_table().await;
    let counted = "INSERT INTO loaded (v) SELECT 'n=' || COUNT(*) FROM loaded; \
                   INSERT INTO loaded (v) VALUES ('after')";
    let publisher = SqlxPublisher::new(&hooked(&url, counted)).await.unwrap();
    publisher.send_batch(values(&["a", "b"])).await.unwrap();
    assert_eq!(loaded_rows(&pool).await, ["old"]);
    finish_load(&publisher, Completed).await.unwrap();
    assert_eq!(
        loaded_rows(&pool).await,
        ["a", "after", "b", "before", "n=3"]
    );

    let (_dir, url, pool) = setup_loaded_table().await;
    let failing = "INSERT INTO missing (v) VALUES ('x')";
    let publisher = SqlxPublisher::new(&hooked(&url, failing)).await.unwrap();
    publisher.send_batch(values(&["a"])).await.unwrap();
    let err = finish_load(&publisher, Completed).await.unwrap_err();
    assert!(format!("{err:#}").contains("after_load"), "{err:#}");
    assert_eq!(loaded_rows(&pool).await, ["old"]);

    let config = SqlxConfig {
        load_mode: None,
        ..hooked(&url, failing)
    };
    let err = SqlxPublisher::new(&config).await.err().expect("rejected");
    assert!(
        err.downcast_ref::<crate::errors::InvalidConfig>().is_some(),
        "{err:#}"
    );
}

#[tokio::test]
async fn load_mode_rejects_a_lookup_query() {
    let (_dir, url, _pool) = setup_loaded_table().await;
    let config = SqlxConfig {
        url,
        table: "loaded".to_string(),
        lookup_query: Some("SELECT v FROM loaded WHERE v = ${payload:v}".to_string()),
        load_mode: Some(crate::models::SqlLoadMode::AtomicAppend),
        ..Default::default()
    };
    let err = SqlxPublisher::new(&config).await.err().expect("rejected");
    assert!(
        err.downcast_ref::<crate::errors::InvalidConfig>().is_some(),
        "{err:#}"
    );
}

#[tokio::test]
async fn load_mode_route_commits_a_drain_and_needs_exit_on_empty() {
    use crate::models::{Endpoint, EndpointType, FileConfig, Route};
    let (dir, url, pool) = setup_loaded_table().await;
    let input_path = dir.path().join("in.jsonl");
    std::fs::write(&input_path, "{\"v\":\"a\"}\n{\"v\":\"b\"}\n").unwrap();
    let input = Endpoint::new(EndpointType::File(FileConfig::new(
        input_path.to_str().unwrap(),
    )));
    let output = Endpoint::new(EndpointType::Sqlx(SqlxConfig {
        url,
        table: "loaded".to_string(),
        insert_query: Some("INSERT INTO loaded (v) VALUES (${payload:v})".to_string()),
        load_mode: Some(crate::models::SqlLoadMode::Replace),
        ..Default::default()
    }));

    let err = Route::new(input.clone(), output.clone())
        .run("load_mode_without_drain")
        .await
        .expect_err("a route that never completes would never commit");
    assert!(format!("{err:#}").contains("exit_on_empty"), "{err:#}");

    let drain = |input: &Endpoint, name: &'static str| {
        let route = Route::new(input.clone(), output.clone()).with_exit_on_empty(true);
        async move {
            let handle = route.run(name).await.unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while handle.outcome().is_none() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the drain did not end");
            handle.outcome()
        }
    };
    let completed = Some(crate::route::RouteOutcome::Completed);
    assert_eq!(drain(&input, "load_mode_drain").await, completed);
    assert_eq!(loaded_rows(&pool).await, ["a", "b"]);

    std::fs::write(&input_path, "{\"v\":\"c\"}\n{\"v\":null}\n").unwrap();
    assert_ne!(drain(&input, "load_mode_rejected").await, completed);
    assert_eq!(
        loaded_rows(&pool).await,
        ["a", "b"],
        "a rejected row rolls the load back"
    );
}

#[tokio::test]
async fn test_sqlx_cursor_reader_emits_generated_columns() {
    let (_dir, url, pool) = setup_arbitrary_table(0).await;
    sqlx::query(
        "CREATE TABLE priced (id INTEGER PRIMARY KEY, price INTEGER, \
         doubled INTEGER GENERATED ALWAYS AS (price * 2) VIRTUAL)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO priced (id, price) VALUES (1, 21)")
        .execute(&pool)
        .await
        .unwrap();
    let config = SqlxConfig {
        url,
        table: "priced".to_string(),
        cursor_column: Some("id".to_string()),
        ..Default::default()
    };
    let mut reader = SqlxCursorReader::new(&config).await.unwrap();
    let batch = reader.receive_batch(10).await.unwrap();
    let row: serde_json::Value = serde_json::from_slice(&batch.messages[0].payload).unwrap();
    assert_eq!(row["doubled"], 42, "{row}");
}

#[tokio::test]
async fn test_sqlx_batch_keeps_every_values_tuple_per_message() {
    for insert_query in [
        "INSERT INTO tagged (v) VALUES (${payload:v}), ('audit')",
        "INSERT INTO tagged (v) VALUES (${payload:v}) /* audit */ , ('audit')",
    ] {
        let (_dir, url, pool) = setup_arbitrary_table(0).await;
        sqlx::query("CREATE TABLE tagged (v TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        let config = SqlxConfig {
            url,
            table: "tagged".to_string(),
            insert_query: Some(insert_query.to_string()),
            ..Default::default()
        };
        let publisher = SqlxPublisher::new(&config).await.unwrap();
        let messages = ["a", "b"]
            .map(|v| CanonicalMessage::new(format!(r#"{{"v":"{v}"}}"#).into_bytes(), None));
        publisher.send_batch(messages.to_vec()).await.unwrap();
        let audits: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tagged WHERE v = 'audit'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            audits, 2,
            "{insert_query}: one audit row per message, as single sends write"
        );
    }
}

#[test]
fn a_mysql_lookup_whose_limit_depends_on_the_sql_mode_runs_per_message() {
    let is_list = |sql: &str, driver: &str| {
        SqlLookup::parse(sql, driver).map(|lookup| matches!(lookup, SqlLookup::List { .. }))
    };
    let escaped = r"SELECT * FROM c WHERE id IN (%{payload:id}) AND t = 'it\'s' LIMIT 1 -- don't";
    let literal = r"SELECT * FROM c WHERE id IN (%{payload:id}) AND t = 'C:\' LIMIT 1 -- 'a'";
    assert!(!is_list(escaped, "MySQL").unwrap());
    assert!(!is_list(literal, "MySQL").unwrap());
    // Both readings agree here.
    let batched = r"SELECT * FROM c WHERE id IN (%{payload:id}) AND t = 'it\'s'";
    let capped = "SELECT * FROM c WHERE id IN (%{payload:id}) LIMIT 1";
    assert!(is_list(batched, "MySQL").unwrap());
    assert!(is_list(capped, "MySQL").is_err());
    assert!(is_list(literal, "PostgreSQL").is_err());
}
