//! `columns: auto`: write each top-level JSON field into the table column of the same name.

use super::{
    AnyQuery, BindValue, CopyPool, MYSQL_COLUMN_TYPES_SQL, SQLITE_COLUMN_TYPES_SQL, audited_sql,
    bind_key, bind_value, classify_sql_error, copy_rows, copy_rows_on, invalid, load::HeldTx,
    open_copy_pool, positional_placeholder, push_copy_value, quote_ident_for,
};
use crate::CanonicalMessage;
use crate::models::SqlxConfig;
use crate::outcomes::SentBatch;
use crate::traits::PublisherError;
use anyhow::anyhow;
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use sqlx::{AnyPool, Row};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tracing::warn;

/// Bind parameters per statement; below the limit of every supported driver.
pub(super) const MAX_BINDS: usize = 30_000;

/// Bytes of INSERT text kept; a full cache starts over. One 30,000-bind statement is about 1 MB.
const SQL_CACHE_BYTES: usize = 8 << 20;

/// The columns, row count and bind types an INSERT statement is built for.
type SqlShape = (Vec<usize>, usize, Vec<PgBind>);

/// `format_type` gives a name a cast accepts, without the length a cast would truncate to.
const PG_COLUMN_CASTS_SQL: &str = "SELECT a.attname::text AS name, format_type(a.atttypid, NULL) AS typname \
     FROM pg_attribute a \
     WHERE a.attrelid = $1::regclass AND a.attnum > 0 AND NOT a.attisdropped \
     ORDER BY a.attnum";

struct TableColumn {
    name: String,
    ident: String,
    /// PostgreSQL only: the column type every bound value is cast to.
    cast: Option<String>,
    /// PostgreSQL array column: a JSON array is written as an array literal.
    array: bool,
    /// PostgreSQL `boolean`: has no cast from a number, so 0 and 1 are written as false and true.
    boolean: bool,
}

/// One record as the columns it names, in table order, and their values.
struct AutoRow {
    columns: Vec<usize>,
    values: Vec<BindValue>,
}

pub(super) struct AutoColumns {
    table: String,
    driver_name: String,
    columns: Vec<TableColumn>,
    by_name: HashMap<String, usize>,
    /// Lower-cased names, without the ones two columns share.
    by_lower_name: HashMap<String, usize>,
    key: Vec<usize>,
    /// Takes the fields without a column of their own, as one JSON object.
    extra: Option<usize>,
    copy_pool: Option<CopyPool>,
    warned_unknown: AtomicBool,
    sql_cache: Mutex<HashMap<SqlShape, Arc<str>>>,
}

/// A payload's top-level fields in document order; names without escapes stay borrowed.
struct Fields<'a>(Vec<(Cow<'a, str>, serde_json::Value)>);

struct FieldName<'a>(Cow<'a, str>);

impl<'de> Deserialize<'de> for FieldName<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NameVisitor;
        impl<'de> Visitor<'de> for NameVisitor {
            type Value = FieldName<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a field name")
            }
            fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(FieldName(Cow::Borrowed(v)))
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(FieldName(Cow::Owned(v.to_owned())))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(FieldName(Cow::Owned(v)))
            }
        }
        deserializer.deserialize_str(NameVisitor)
    }
}

impl<'de> Deserialize<'de> for Fields<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldsVisitor;
        impl<'de> Visitor<'de> for FieldsVisitor {
            type Value = Fields<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut fields: Vec<(Cow<str>, serde_json::Value)> =
                    Vec::with_capacity(map.size_hint().unwrap_or(8));
                // Wide records look a repeated name up by hash instead of a scan.
                let mut index: Option<HashMap<Cow<str>, usize>> = None;
                while let Some((FieldName(name), value)) = map.next_entry()? {
                    if index.is_none() && fields.len() >= 32 {
                        let built = fields.iter().enumerate().map(|(i, (n, _))| (n.clone(), i));
                        index = Some(built.collect());
                    }
                    let seen = match &index {
                        Some(index) => index.get(&name).copied(),
                        None => fields.iter().position(|(n, _)| *n == name),
                    };
                    // A repeated name keeps its first position and its last value, as a JSON map does.
                    match seen {
                        Some(at) => fields[at].1 = value,
                        None => {
                            if let Some(index) = &mut index {
                                index.insert(name.clone(), fields.len());
                            }
                            fields.push((name, value));
                        }
                    }
                }
                Ok(Fields(fields))
            }
        }
        deserializer.deserialize_map(FieldsVisitor)
    }
}

fn split_table(table: &str, quote: char, default_schema: &str) -> (String, String) {
    match table.split_once('.') {
        Some((schema, name)) => (
            schema.trim_matches(quote).to_string(),
            name.trim_matches(quote).to_string(),
        ),
        None => (
            default_schema.to_string(),
            table.trim_matches(quote).to_string(),
        ),
    }
}

fn json_bind(value: serde_json::Value) -> BindValue {
    match value {
        serde_json::Value::Null => BindValue::Null,
        serde_json::Value::Bool(b) => BindValue::Bool(b),
        serde_json::Value::String(s) => BindValue::Text(s),
        // An integer beyond i64 goes as text: a float would round it.
        serde_json::Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => BindValue::Int(i),
            (None, Some(f)) if !n.is_u64() => BindValue::Float(f),
            _ => BindValue::Text(n.to_string()),
        },
        nested => BindValue::Text(nested.to_string()),
    }
}

/// The type a PostgreSQL statement binds one column as, spelled out as `$n::int8`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum PgBind {
    Int,
    Float,
    /// Integers and floats in one column: sent as text, exact, and rounded like a float.
    Numeric,
    Bool,
    Text,
}

impl PgBind {
    fn of(value: &BindValue) -> Option<Self> {
        match value {
            BindValue::Null => None,
            BindValue::Int(_) => Some(Self::Int),
            BindValue::Float(_) => Some(Self::Float),
            BindValue::Bool(_) => Some(Self::Bool),
            BindValue::Text(_) => Some(Self::Text),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Int => "int8",
            Self::Float => "float8",
            Self::Numeric => "numeric",
            Self::Bool => "bool",
            Self::Text => "text",
        }
    }

    /// Other mixed types become text, which keeps every value exact.
    fn join(a: Option<Self>, b: Option<Self>) -> Option<Self> {
        match (a, b) {
            (None, x) | (x, None) => x,
            (Some(a), Some(b)) if a == b => Some(a),
            (Some(Self::Int | Self::Float | Self::Numeric), Some(Self::Int | Self::Float)) => {
                Some(Self::Numeric)
            }
            _ => Some(Self::Text),
        }
    }

    fn coerce(self, value: BindValue) -> BindValue {
        match (self, value) {
            (Self::Text | Self::Numeric, BindValue::Int(i)) => BindValue::Text(i.to_string()),
            (Self::Text | Self::Numeric, BindValue::Float(f)) => BindValue::Text(f.to_string()),
            (Self::Text, BindValue::Bool(b)) => BindValue::Text(b.to_string()),
            (_, value) => value,
        }
    }
}

/// Binds `value` as `bind`, so a NULL carries the column's bind type too.
fn bind_typed<'q>(query: AnyQuery<'q>, value: BindValue, bind: Option<&PgBind>) -> AnyQuery<'q> {
    match (value, bind) {
        (BindValue::Null, Some(PgBind::Int)) => query.bind(None::<i64>),
        (BindValue::Null, Some(PgBind::Float)) => query.bind(None::<f64>),
        (BindValue::Null, Some(PgBind::Bool)) => query.bind(None::<bool>),
        (value, _) => bind_value(query, value),
    }
}

/// A JSON array as a PostgreSQL array literal: `{1,NULL,"a \"b\""}`.
fn pg_array_literal(items: &[serde_json::Value], out: &mut String) {
    out.push('{');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match item {
            serde_json::Value::Null => out.push_str("NULL"),
            serde_json::Value::Bool(b) => out.push_str(if *b { "t" } else { "f" }),
            serde_json::Value::Number(n) => out.push_str(&n.to_string()),
            serde_json::Value::Array(nested) => pg_array_literal(nested, out),
            serde_json::Value::String(_) | serde_json::Value::Object(_) => {
                let text = match item {
                    serde_json::Value::String(s) => s.clone(),
                    object => object.to_string(),
                };
                out.push('"');
                for ch in text.chars() {
                    if matches!(ch, '"' | '\\') {
                        out.push('\\');
                    }
                    out.push(ch);
                }
                out.push('"');
            }
        }
    }
    out.push('}');
}

impl AutoColumns {
    pub(super) async fn new(
        pool: &AnyPool,
        driver_name: &str,
        config: &SqlxConfig,
    ) -> anyhow::Result<Self> {
        let table = &config.table;
        if config.insert_query.is_some() {
            return Err(invalid(
                "`columns` and `insert_query` both say how a row is written; set only one",
            ));
        }
        if config.auto_create_table {
            return Err(invalid(
                "`columns: auto` writes into an existing table; `auto_create_table` creates the single-`payload` queue table. Create the table, or drop one of the two",
            ));
        }
        let (sql, binds) = match driver_name {
            "PostgreSQL" => (PG_COLUMN_CASTS_SQL, vec![table.clone()]),
            "MySQL" | "MariaDB" => {
                let (schema, name) = split_table(table, '`', "");
                (MYSQL_COLUMN_TYPES_SQL, vec![schema, name])
            }
            "SQLite" => {
                let (schema, name) = split_table(table, '"', "main");
                (SQLITE_COLUMN_TYPES_SQL, vec![name, schema])
            }
            other => {
                return Err(invalid(format!(
                    "`columns: auto` is not supported for {other}; use an `insert_query`"
                )));
            }
        };
        let mut query = sqlx::query(sql);
        for bind in binds {
            query = query.bind(bind);
        }
        let rows = match query.fetch_all(pool).await {
            Ok(rows) => rows,
            // PostgreSQL: `regclass` rejects an unknown table (42P01).
            Err(e)
                if e.as_database_error()
                    .is_some_and(|d| d.code().as_deref() == Some("42P01")) =>
            {
                Vec::new()
            }
            Err(e) => {
                return Err(anyhow!(e).context(format!("reading the columns of table '{table}'")));
            }
        };
        if rows.is_empty() {
            return Err(invalid(format!(
                "table '{table}' does not exist; `columns: auto` writes into an existing table"
            )));
        }
        let mut columns = Vec::with_capacity(rows.len());
        for row in &rows {
            let name: String = row.try_get("name")?;
            let cast = match driver_name {
                "PostgreSQL" => Some(row.try_get::<String, _>("typname")?),
                _ => None,
            };
            columns.push(TableColumn {
                ident: quote_ident_for(driver_name, &name),
                name,
                array: cast.as_ref().is_some_and(|c| c.ends_with("[]")),
                boolean: cast.as_deref() == Some("boolean"),
                cast,
            });
        }

        let by_name: HashMap<String, usize> = columns
            .iter()
            .enumerate()
            .map(|(i, c)| (c.name.clone(), i))
            .collect();
        let mut by_lower_name: HashMap<String, usize> = HashMap::new();
        let mut shared = Vec::new();
        for (i, column) in columns.iter().enumerate() {
            let lower = column.name.to_lowercase();
            if by_lower_name.insert(lower.clone(), i).is_some() {
                shared.push(lower);
            }
        }
        for lower in shared {
            by_lower_name.remove(&lower);
        }

        let mut key = Vec::new();
        let mut extra = None;
        let named = config
            .key
            .iter()
            .flat_map(|k| k.split(','))
            .map(|name| ("key", name.trim()))
            .chain(
                config
                    .extra_column
                    .iter()
                    .map(|name| ("extra_column", name.trim())),
            );
        for (option, name) in named {
            let index = by_name
                .get(name)
                .or_else(|| by_lower_name.get(&name.to_lowercase()));
            match index {
                Some(index) if option == "key" => key.push(*index),
                Some(index) => extra = Some(*index),
                None => {
                    return Err(invalid(format!(
                        "`{option}` column '{name}' is not a column of table '{table}' (columns: {})",
                        columns
                            .iter()
                            .map(|c| c.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )));
                }
            }
        }

        let copy_pool = if config.bulk_copy {
            if driver_name != "PostgreSQL" {
                return Err(invalid(format!(
                    "bulk_copy is only supported for PostgreSQL (driver: {driver_name})."
                )));
            }
            if !key.is_empty() {
                return Err(invalid(
                    "bulk_copy cannot update existing rows (COPY has no ON CONFLICT); drop `key` or `bulk_copy`",
                ));
            }
            Some(open_copy_pool(config).await?)
        } else {
            None
        };

        Ok(Self {
            table: table.clone(),
            driver_name: driver_name.to_string(),
            columns,
            by_name,
            by_lower_name,
            key,
            extra,
            copy_pool,
            warned_unknown: AtomicBool::new(false),
            sql_cache: Mutex::new(HashMap::new()),
        })
    }

    fn column_names(&self) -> String {
        let names: Vec<&str> = self.columns.iter().map(|c| c.name.as_str()).collect();
        names.join(", ")
    }

    fn column_value(&self, index: usize, value: serde_json::Value) -> BindValue {
        let column = &self.columns[index];
        match value {
            serde_json::Value::Array(items) if column.array => {
                let mut literal = String::new();
                pg_array_literal(&items, &mut literal);
                BindValue::Text(literal)
            }
            other => match json_bind(other) {
                BindValue::Int(n @ (0 | 1)) if column.boolean => BindValue::Bool(n == 1),
                bound => bound,
            },
        }
    }

    /// PostgreSQL: one bind type per column of `run`, with the values converted to it.
    /// The types go into the SQL, so a cached statement always meets the types it was
    /// prepared with. Empty for the other drivers.
    fn pg_binds(&self, run: &mut [AutoRow]) -> Vec<PgBind> {
        if self.driver_name != "PostgreSQL" {
            return Vec::new();
        }
        let width = run.first().map_or(0, |row| row.values.len());
        let mut binds = vec![None; width];
        for row in run.iter() {
            for (bind, value) in binds.iter_mut().zip(&row.values) {
                *bind = PgBind::join(*bind, PgBind::of(value));
            }
        }
        let binds: Vec<PgBind> = binds
            .into_iter()
            .map(|bind| bind.unwrap_or(PgBind::Text))
            .collect();
        for row in run.iter_mut() {
            for (value, bind) in row.values.iter_mut().zip(&binds) {
                *value = bind.coerce(std::mem::replace(value, BindValue::Null));
            }
        }
        binds
    }

    /// The record's fields as column values. A field without a column goes into
    /// `extra_column`, or is left out.
    fn row(&self, message: &CanonicalMessage) -> Result<AutoRow, PublisherError> {
        let fields = match serde_json::from_slice::<Fields>(&message.payload) {
            Ok(Fields(fields)) => fields,
            _ => {
                return Err(PublisherError::NonRetryable(anyhow!(
                    "`columns: auto` needs a JSON object as payload"
                )));
            }
        };
        // Per column: the value, and the field name when it matched only by case.
        let mut cells: Vec<(usize, serde_json::Value, Option<String>)> =
            Vec::with_capacity(fields.len());
        let mut unmapped = serde_json::Map::new();
        for (field, value) in fields {
            let exact = self.by_name.get(field.as_ref());
            let Some(&index) = exact.or_else(|| self.by_lower_name.get(&field.to_lowercase()))
            else {
                unmapped.insert(field.into_owned(), value);
                continue;
            };
            let loose = exact.is_none().then(|| field.into_owned());
            match cells.iter_mut().find(|(i, ..)| *i == index) {
                None => cells.push((index, value, loose)),
                // The field with the column's exact name wins; the other one has no column.
                Some(cell) => match (loose, cell.2.take()) {
                    (None, Some(displaced)) => {
                        unmapped.insert(displaced, std::mem::replace(&mut cell.1, value));
                    }
                    (Some(field), earlier) => {
                        cell.2 = earlier;
                        unmapped.insert(field, value);
                    }
                    (None, None) => cell.1 = value,
                },
            }
        }

        if let (Some(index), false) = (self.extra, unmapped.is_empty()) {
            match cells.iter_mut().find(|(i, ..)| *i == index) {
                None => {
                    let collected = serde_json::Value::Object(std::mem::take(&mut unmapped));
                    cells.push((index, collected, None));
                }
                // The record fills the column itself: its own keys win over collected ones.
                Some((_, own, _)) => {
                    // A SQL source delivers a JSON column as text.
                    if let Some(parsed) = own.as_str().and_then(|s| serde_json::from_str(s).ok()) {
                        *own = parsed;
                    }
                    match own {
                        serde_json::Value::Object(own) => {
                            for (field, value) in std::mem::take(&mut unmapped) {
                                own.entry(field).or_insert(value);
                            }
                        }
                        serde_json::Value::Null => {
                            *own = serde_json::Value::Object(std::mem::take(&mut unmapped))
                        }
                        _ => {}
                    }
                }
            }
        }
        if cells.is_empty() {
            let fields: Vec<&str> = unmapped.keys().map(String::as_str).collect();
            return Err(PublisherError::NonRetryable(anyhow!(
                "no field of the record ({}) is a column of table '{}' (columns: {})",
                fields.join(", "),
                self.table,
                self.column_names()
            )));
        }
        if !unmapped.is_empty() {
            self.warn_unmapped(unmapped.keys().map(String::as_str));
        }

        cells.sort_by_key(|(index, ..)| *index);
        let mut columns = Vec::with_capacity(cells.len());
        let mut values = Vec::with_capacity(cells.len());
        for (index, value, _) in cells {
            let nested = value.is_object() || value.is_array();
            let value = self.column_value(index, value);
            // A nested value is JSON text, where the NUL is the escape `\u0000`.
            if matches!(&value, BindValue::Text(s) if s.contains('\0') || (nested && s.contains("\\u0000")))
            {
                return Err(PublisherError::NonRetryable(anyhow!(
                    "field '{}' contains a NUL character, which a SQL text or JSON column cannot store",
                    self.columns[index].name
                )));
            }
            columns.push(index);
            values.push(value);
        }
        Ok(AutoRow { columns, values })
    }

    fn warn_unmapped<'a>(&self, fields: impl Iterator<Item = &'a str>) {
        if !self.warned_unknown.swap(true, Ordering::Relaxed) {
            let fields: Vec<&str> = fields.collect();
            warn!(
                table = %self.table,
                "Fields without a column of the same name are not written: {}. Further occurrences are not logged.",
                fields.join(", ")
            );
        }
    }

    /// PostgreSQL rejects a statement that updates one row twice: the last record of a key wins.
    fn last_per_key(&self, rows: Vec<AutoRow>) -> Vec<AutoRow> {
        if self.key.is_empty() || self.driver_name != "PostgreSQL" || rows.len() < 2 {
            return rows;
        }
        let key_of = |row: &AutoRow| -> Option<Vec<String>> {
            self.key
                .iter()
                .map(|k| {
                    let at = row.columns.iter().position(|c| c == k)?;
                    bind_key(&row.values[at])
                })
                .collect()
        };
        let mut last: HashMap<Vec<String>, usize> = HashMap::new();
        for (i, row) in rows.iter().enumerate() {
            if let Some(key) = key_of(row) {
                last.insert(key, i);
            }
        }
        rows.into_iter()
            .enumerate()
            .filter(|(i, row)| key_of(row).is_none_or(|key| last.get(&key) == Some(i)))
            .map(|(_, row)| row)
            .collect()
    }

    fn column_list(&self, columns: &[usize]) -> String {
        let idents: Vec<&str> = columns
            .iter()
            .map(|c| self.columns[*c].ident.as_str())
            .collect();
        idents.join(", ")
    }

    /// The clause that turns the insert into an update of the row with the same key.
    fn upsert_clause(&self, columns: &[usize]) -> String {
        if self.key.is_empty() {
            return String::new();
        }
        let mysql = matches!(self.driver_name.as_str(), "MySQL" | "MariaDB");
        let updates: Vec<String> = columns
            .iter()
            .filter(|c| !self.key.contains(c))
            .map(|c| {
                let ident = &self.columns[*c].ident;
                match mysql {
                    true => format!("{ident} = VALUES({ident})"),
                    false => format!("{ident} = EXCLUDED.{ident}"),
                }
            })
            .collect();
        let first_key = &self.columns[self.key[0]].ident;
        match (mysql, updates.is_empty()) {
            (true, true) => format!(" ON DUPLICATE KEY UPDATE {first_key} = {first_key}"),
            (true, false) => format!(" ON DUPLICATE KEY UPDATE {}", updates.join(", ")),
            (false, true) => format!(" ON CONFLICT ({}) DO NOTHING", self.column_list(&self.key)),
            (false, false) => format!(
                " ON CONFLICT ({}) DO UPDATE SET {}",
                self.column_list(&self.key),
                updates.join(", ")
            ),
        }
    }

    /// [`build_insert_sql`](Self::build_insert_sql), built once per shape.
    fn insert_sql(&self, columns: &[usize], rows: usize, binds: &[PgBind]) -> Arc<str> {
        let shape = (columns.to_vec(), rows, binds.to_vec());
        let cached = |cache: &Mutex<HashMap<SqlShape, Arc<str>>>| {
            cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&shape)
                .cloned()
        };
        if let Some(sql) = cached(&self.sql_cache) {
            return sql;
        }
        let sql: Arc<str> = self.build_insert_sql(columns, rows, binds).into();
        let mut cache = self.sql_cache.lock().unwrap_or_else(|e| e.into_inner());
        let held: usize = cache.values().map(|s| s.len()).sum();
        if held + sql.len() > SQL_CACHE_BYTES {
            cache.clear();
        }
        cache.insert(shape, sql.clone());
        sql
    }

    /// `binds`: PostgreSQL only, the type each column is bound as, from [`pg_binds`].
    fn build_insert_sql(&self, columns: &[usize], rows: usize, binds: &[PgBind]) -> String {
        let mut sql = format!(
            "INSERT INTO {} ({}) VALUES ",
            self.table,
            self.column_list(columns)
        );
        let mut index = 1;
        for row in 0..rows {
            sql.push_str(if row > 0 { ", (" } else { "(" });
            for (i, column) in columns.iter().enumerate() {
                if i > 0 {
                    sql.push_str(", ");
                }
                let placeholder = positional_placeholder(&self.driver_name, index);
                let _ = match (&self.columns[*column].cast, binds.get(i)) {
                    (Some(cast), Some(bind)) => {
                        write!(sql, "CAST({placeholder}::{} AS {cast})", bind.name())
                    }
                    (Some(cast), None) => write!(sql, "CAST({placeholder} AS {cast})"),
                    (None, _) => sql.write_str(&placeholder),
                };
                index += 1;
            }
            sql.push(')');
        }
        sql.push_str(&self.upsert_clause(columns));
        sql
    }

    /// Consecutive rows naming the same columns share a statement: a column a record does not
    /// name keeps its default on insert and its value on update.
    fn statements(&self, rows: Vec<AutoRow>) -> Vec<(Vec<usize>, Vec<AutoRow>)> {
        let mut runs: Vec<(Vec<usize>, Vec<AutoRow>)> = Vec::new();
        for row in rows {
            let per_statement = (MAX_BINDS / row.columns.len()).max(1);
            match runs.last_mut() {
                Some((columns, run)) if *columns == row.columns && run.len() < per_statement => {
                    run.push(row)
                }
                _ => runs.push((row.columns.clone(), vec![row])),
            }
        }
        runs
    }

    pub(super) async fn send(
        &self,
        pool: &AnyPool,
        messages: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        #[cfg(all(feature = "arrow", feature = "sqlx"))]
        if let Some(copy_pool) = self.copy_pool.as_ref().filter(|_| arrow_blocks(&messages)) {
            return self.send_arrow(copy_pool, messages).await;
        }
        let mut rows = Vec::with_capacity(messages.len());
        let mut kept = Vec::with_capacity(messages.len());
        let mut failed = Vec::new();
        for message in messages {
            match self.row(&message) {
                Ok(row) => {
                    rows.push(row);
                    kept.push(message);
                }
                Err(e) => failed.push((message, e)),
            }
        }
        match self.write(pool, None, rows).await {
            Err(PublisherError::NonRetryable(e)) if kept.len() > 1 => {
                warn!(table = %self.table, error = %e, "SQLx batch rejected; writing it one record at a time");
                failed.extend(self.write_isolating(pool, kept).await?);
            }
            other => other?,
        }
        Ok(SentBatch::from_failures(failed))
    }

    pub(super) fn copy_pool(&self) -> Option<&CopyPool> {
        self.copy_pool.as_ref()
    }

    /// `load_mode`: every record into the held transaction; one rejected record fails the batch.
    pub(super) async fn send_held(
        &self,
        pool: &AnyPool,
        held: &mut HeldTx,
        messages: &[CanonicalMessage],
    ) -> Result<(), PublisherError> {
        #[cfg(all(feature = "arrow", feature = "sqlx"))]
        if self.copy_pool.is_some() && arrow_blocks(messages) {
            let batches = crate::support::pack::read_arrow_blocks(messages.to_vec())
                .map_err(PublisherError::NonRetryable)?;
            let copies = self.arrow_copies(&batches, 0, usize::MAX)?;
            return copy_rows_on(held.pg()?, &copies).await;
        }
        let rows = messages
            .iter()
            .map(|message| self.row(message))
            .collect::<Result<Vec<_>, _>>()?;
        self.write(pool, Some(held), rows).await
    }

    /// Redoes a batch the database rejected, a savepoint per record, and returns the
    /// rejected ones; any other failure rolls every write of the redo back.
    async fn write_isolating(
        &self,
        pool: &AnyPool,
        messages: Vec<CanonicalMessage>,
    ) -> Result<Vec<(CanonicalMessage, PublisherError)>, PublisherError> {
        use sqlx::Acquire;
        let retryable = |e: sqlx::Error| PublisherError::Retryable(anyhow!(e));
        let mut tx = pool.begin().await.map_err(retryable)?;
        let mut failed = Vec::new();
        for message in messages {
            let row = match self.row(&message) {
                Ok(row) => row,
                Err(e) => {
                    failed.push((message, e));
                    continue;
                }
            };
            let mut run = [row];
            let binds = self.pg_binds(&mut run);
            let [row] = run;
            let sql = self.insert_sql(&row.columns, 1, &binds);
            let mut query = sqlx::query(audited_sql(&sql)).persistent(false);
            for (i, value) in row.values.into_iter().enumerate() {
                query = bind_typed(query, value, binds.get(i));
            }
            let mut step = tx.begin().await.map_err(retryable)?;
            match query.execute(&mut *step).await.map_err(classify_sql_error) {
                Ok(_) => step.commit().await.map_err(retryable)?,
                Err(e @ PublisherError::NonRetryable(_)) => {
                    step.rollback().await.map_err(retryable)?;
                    failed.push((message, e));
                }
                Err(e) => return Err(e),
            }
        }
        tx.commit().await.map_err(retryable)?;
        Ok(failed)
    }

    /// Writes the rows with as few statements as their shapes allow; all of them or none.
    /// With `held`, it writes into that transaction and leaves committing to its owner.
    async fn write(
        &self,
        pool: &AnyPool,
        mut held: Option<&mut HeldTx>,
        rows: Vec<AutoRow>,
    ) -> Result<(), PublisherError> {
        let statements = self.statements(rows);
        let retryable = |e: sqlx::Error| PublisherError::Retryable(anyhow!(e));

        if let Some(copy_pool) = &self.copy_pool {
            let mut copies = Vec::with_capacity(statements.len());
            for (columns, run) in statements {
                let stmt = format!(
                    "COPY {} ({}) FROM STDIN WITH (FORMAT text)",
                    self.table,
                    self.column_list(&columns)
                );
                let mut buf = String::new();
                for row in run {
                    for (i, value) in row.values.into_iter().enumerate() {
                        if i > 0 {
                            buf.push('\t');
                        }
                        push_copy_value(&mut buf, value);
                    }
                    buf.push('\n');
                }
                copies.push((stmt, buf));
            }
            return match held {
                Some(held) => copy_rows_on(held.pg()?, &copies).await,
                None => copy_rows(copy_pool, &copies).await,
            };
        }

        // One statement is atomic by itself; several need a transaction.
        let mut tx = match (&held, statements.len()) {
            (Some(_), _) | (None, 0 | 1) => None,
            (None, _) => Some(pool.begin().await.map_err(retryable)?),
        };
        for (columns, run) in statements {
            let mut run = self.last_per_key(run);
            let binds = self.pg_binds(&mut run);
            let sql = self.insert_sql(&columns, run.len(), &binds);
            // Cached: on PostgreSQL the bind types are part of the SQL text.
            let mut query = sqlx::query(audited_sql(&sql));
            for row in run {
                for (i, value) in row.values.into_iter().enumerate() {
                    query = bind_typed(query, value, binds.get(i));
                }
            }
            match (&mut held, &mut tx) {
                (Some(held), _) => query.execute(held.any()?).await,
                (None, Some(tx)) => query.execute(&mut **tx).await,
                (None, None) => query.execute(pool).await,
            }
            .map_err(classify_sql_error)?;
        }
        if let Some(tx) = tx {
            tx.commit().await.map_err(retryable)?;
        }
        Ok(())
    }
}

/// Whether every message is an Arrow block.
#[cfg(all(feature = "arrow", feature = "sqlx"))]
fn arrow_blocks(messages: &[CanonicalMessage]) -> bool {
    use crate::support::pack::{ARROW_STREAM, is_block};
    messages.iter().all(|m| is_block(m, ARROW_STREAM))
}

/// `bulk_copy` with Arrow blocks: each column goes into the COPY text as it is, without JSON.
#[cfg(all(feature = "arrow", feature = "sqlx"))]
impl AutoColumns {
    pub(super) fn takes_arrow(&self) -> Result<(), &'static str> {
        match (&self.copy_pool, self.extra) {
            (None, _) => Err("Arrow blocks go into a table with `bulk_copy`"),
            (_, Some(_)) => Err("`extra_column` collects each record's other fields"),
            _ => Ok(()),
        }
    }

    /// Copies the rows; when Postgres refuses some, halves the rows until it finds them, in
    /// one transaction with a savepoint per part, so any other failure writes nothing.
    async fn send_arrow(
        &self,
        copy_pool: &CopyPool,
        blocks: Vec<CanonicalMessage>,
    ) -> Result<SentBatch, PublisherError> {
        use crate::support::pack::{arrow_row_block, read_arrow_blocks};
        use sqlx::Acquire;
        let batches = read_arrow_blocks(blocks).map_err(PublisherError::NonRetryable)?;
        let count = batches.iter().map(|(_, b)| b.num_rows()).sum();
        let copied = match self.arrow_copies(&batches, 0, count) {
            Ok(copies) => copy_rows(copy_pool, &copies).await,
            Err(e) => Err(e),
        };
        match copied {
            Ok(()) => return Ok(SentBatch::Ack),
            Err(PublisherError::NonRetryable(e)) if count > 1 => {
                warn!(table = %self.table, error = %e, "A batch failed; looking for the rows that fail");
            }
            Err(PublisherError::NonRetryable(e)) => {
                let failed = (0..count)
                    .map(|at| {
                        let row = arrow_row_block(&batches, at)?;
                        Ok((row, PublisherError::NonRetryable(anyhow!("{e:#}"))))
                    })
                    .collect::<anyhow::Result<_>>()
                    .map_err(PublisherError::NonRetryable)?;
                return Ok(SentBatch::from_failures(failed));
            }
            Err(e) => return Err(e),
        }
        let retryable = |e: sqlx::Error| PublisherError::Retryable(anyhow!(e));
        let mut tx = copy_pool.begin().await.map_err(retryable)?;
        let mut failed = Vec::new();
        let middle = count / 2;
        let mut parts = vec![(middle, count), (0, middle)];
        while let Some((from, to)) = parts.pop() {
            let copied = match self.arrow_copies(&batches, from, to) {
                Ok(copies) => {
                    let mut step = tx.begin().await.map_err(retryable)?;
                    match copy_rows_on(&mut step, &copies).await {
                        Ok(()) => step.commit().await.map_err(retryable),
                        Err(e) => {
                            step.rollback().await.map_err(retryable)?;
                            Err(e)
                        }
                    }
                }
                Err(e) => Err(e),
            };
            match copied {
                Ok(()) => {}
                Err(PublisherError::NonRetryable(_)) if to - from > 1 => {
                    let middle = from + (to - from) / 2;
                    parts.extend([(middle, to), (from, middle)]);
                }
                Err(PublisherError::NonRetryable(e)) => {
                    let row =
                        arrow_row_block(&batches, from).map_err(PublisherError::NonRetryable)?;
                    failed.push((row, PublisherError::NonRetryable(e)));
                }
                Err(e) => return Err(e),
            }
        }
        tx.commit().await.map_err(retryable)?;
        Ok(SentBatch::from_failures(failed))
    }

    /// One COPY per record batch for rows `from..to`.
    fn arrow_copies(
        &self,
        batches: &[(u128, arrow_array::RecordBatch)],
        from: usize,
        to: usize,
    ) -> Result<Vec<(String, String)>, PublisherError> {
        // Blocks with the same columns share one COPY: each extra one costs a transaction.
        let mut copies: Vec<(String, String)> = Vec::new();
        for batch in crate::support::pack::arrow_slices(batches, from, to) {
            let (stmt, buf) = self
                .arrow_copy(&batch)
                .map_err(|e| PublisherError::NonRetryable(anyhow!(e)))?;
            match copies.last_mut() {
                Some((last, rows)) if *last == stmt => rows.push_str(&buf),
                _ => copies.push((stmt, buf)),
            }
        }
        Ok(copies)
    }

    fn arrow_copy(&self, batch: &arrow_array::RecordBatch) -> Result<(String, String), String> {
        let schema = batch.schema();
        let names: Vec<&str> = schema.fields().iter().map(|f| f.name().as_str()).collect();
        // Per used field: its position and its column. A column's exact name wins.
        let mut used: Vec<(usize, usize)> = Vec::with_capacity(names.len());
        for exact in [true, false] {
            for (at, name) in names.iter().enumerate() {
                let index = match exact {
                    true => self.by_name.get(*name),
                    false => self.by_lower_name.get(&name.to_lowercase()),
                };
                if let Some(&index) = index
                    && !used.iter().any(|&(a, i)| a == at || i == index)
                {
                    used.push((at, index));
                }
            }
        }
        let unmapped = (names.iter().enumerate())
            .filter(|(at, _)| !used.iter().any(|(a, _)| a == at))
            .map(|(_, name)| *name);
        if used.is_empty() {
            return Err(format!(
                "no field of the record ({}) is a column of table '{}' (columns: {})",
                names.join(", "),
                self.table,
                self.column_names()
            ));
        }
        if used.len() < names.len() {
            self.warn_unmapped(unmapped);
        }
        let columns = (used.iter())
            .map(|&(at, _)| super::arrow::CopyColumn::new(batch.column(at)))
            .collect::<Result<Vec<_>, _>>()?;
        let mut buf = String::new();
        for row in 0..batch.num_rows() {
            for (n, column) in columns.iter().enumerate() {
                if n > 0 {
                    buf.push('\t');
                }
                column.push(&mut buf, row)?;
            }
            buf.push('\n');
        }
        let targets: Vec<usize> = used.iter().map(|&(_, index)| index).collect();
        let stmt = format!(
            "COPY {} ({}) FROM STDIN WITH (FORMAT text)",
            self.table,
            self.column_list(&targets)
        );
        Ok((stmt, buf))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_names_one_bind_type_per_column_in_the_sql() {
        let column = |name: &str, cast: &str| TableColumn {
            name: name.into(),
            ident: name.into(),
            cast: Some(cast.into()),
            array: false,
            boolean: false,
        };
        let auto = AutoColumns {
            table: "t".into(),
            driver_name: "PostgreSQL".into(),
            columns: vec![
                column("a", "bigint"),
                column("b", "numeric"),
                column("c", "text"),
            ],
            by_name: HashMap::new(),
            by_lower_name: HashMap::new(),
            key: Vec::new(),
            extra: None,
            copy_pool: None,
            warned_unknown: AtomicBool::new(false),
            sql_cache: Mutex::new(HashMap::new()),
        };
        let row = |values| AutoRow {
            columns: vec![0, 1, 2],
            values,
        };
        let mut run = [
            row(vec![
                BindValue::Int(1),
                BindValue::Int(2),
                BindValue::Int(3),
            ]),
            row(vec![
                BindValue::Null,
                BindValue::Float(2.5),
                BindValue::Text("x".into()),
            ]),
        ];
        let binds = auto.pg_binds(&mut run);
        // int8 next to a NULL; numeric for an integer beside a float; text otherwise.
        assert_eq!(binds, [PgBind::Int, PgBind::Numeric, PgBind::Text]);
        assert_eq!(run[0].values[1], BindValue::Text("2".into()));
        assert_eq!(run[1].values[1], BindValue::Text("2.5".into()));
        assert_eq!(run[0].values[2], BindValue::Text("3".into()));
        assert_eq!(
            &*auto.insert_sql(&[0, 1, 2], 1, &binds),
            "INSERT INTO t (a, b, c) VALUES \
             (CAST($1::int8 AS bigint), CAST($2::numeric AS numeric), CAST($3::text AS text))"
        );
    }

    #[test]
    fn fields_read_like_a_json_map() {
        let Fields(fields) = serde_json::from_slice(br#"{"a":1,"b\u0041":2,"a":3}"#).unwrap();
        let fields: Vec<(&str, i64)> = fields
            .iter()
            .map(|(n, v)| (n.as_ref(), v.as_i64().unwrap()))
            .collect();
        assert_eq!(fields, [("a", 3), ("bA", 2)]);
        assert!(serde_json::from_slice::<Fields>(b"[1]").is_err());
    }

    #[test]
    fn json_array_becomes_a_postgres_array_literal() {
        let items = serde_json::json!([1, null, true, "a \"b\" \\", [2.5], {"k": 1}]);
        let mut out = String::new();
        pg_array_literal(items.as_array().unwrap(), &mut out);
        assert_eq!(out, r#"{1,NULL,t,"a \"b\" \\",{2.5},"{\"k\":1}"}"#);
    }
}
