//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Arrow blocks from the cursor reader, read with Postgres' binary `COPY`, as DuckDB and ADBC
//! read it. A column's Postgres type decides its Arrow type, as the ADBC driver maps them;
//! `numeric` and types without an Arrow match stay exact as text.

use super::copy::{CursorField, be, cursor_name, fields};
use super::cursor::ReadColumn;
use crate::CanonicalMessage;
use crate::support::pack::{ARROW_STREAM, PACK_COUNT_KEY, PACK_FORMAT_KEY};
use anyhow::Context;
use arrow_array::ArrayRef;
use arrow_array::builder::{
    BinaryBuilder, BooleanBuilder, Date32Builder, Float32Builder, Float64Builder, Int16Builder,
    Int32Builder, Int64Builder, StringBuilder, Time64MicrosecondBuilder,
    TimestampMicrosecondBuilder,
};
use arrow_schema::{DataType, Field, Schema, SchemaRef, TimeUnit};
use bytes::Bytes;
use std::sync::Arc;

/// Name of the extra column that carries a cursor whose Arrow form isn't its compared form.
const CURSOR_ALIAS: &str = "mqb_cursor";
/// Postgres counts timestamps from 2000-01-01, Arrow from 1970-01-01.
const PG_EPOCH_MICROS: i64 = 946_684_800_000_000;
const PG_EPOCH_DAYS: i32 = 10_957;

/// The reads of a table whose rows go out as Arrow blocks.
pub(super) struct TypedRead {
    pub projection: String,
    pub cursor: CursorField,
    pub block: ArrowBlock,
}

/// The expression that reads a Postgres column and its Arrow type; `None` for an array.
fn pg_column(typname: &str, ident: &str) -> Option<(String, DataType)> {
    let data_type = match typname {
        "bool" => DataType::Boolean,
        "int2" => DataType::Int16,
        "int4" => DataType::Int32,
        "int8" => DataType::Int64,
        "float4" => DataType::Float32,
        "float8" => DataType::Float64,
        "bytea" => DataType::Binary,
        "text" | "varchar" | "citext" => DataType::Utf8,
        "timestamptz" => DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
        "timestamp" => DataType::Timestamp(TimeUnit::Microsecond, None),
        "date" => DataType::Date32,
        "time" => DataType::Time64(TimeUnit::Microsecond),
        _ if typname.starts_with('_') => return None,
        _ => return Some((format!("{ident}::text"), DataType::Utf8)),
    };
    Some((ident.to_string(), data_type))
}

fn aliased(expr: &str, ident: &str) -> String {
    if expr == ident {
        expr.to_string()
    } else {
        format!("{expr} AS {ident}")
    }
}

/// The typed reads of a Postgres table, or `None` when a column has no Arrow type here
/// (arrays), the rows render as `postgres_cdc` writes them, or the cursor column isn't among
/// the columns: those tables stay on rows.
pub(super) fn pg_typed_read(columns: &[ReadColumn], cursor_column: &str) -> Option<TypedRead> {
    if columns.iter().any(|c| c.render.is_pg_text()) {
        return None;
    }
    let cursor = cursor_name(cursor_column);
    let mut parts = Vec::with_capacity(columns.len() + 1);
    let mut fields = Vec::with_capacity(columns.len());
    let mut cursor_at = None;
    for (index, column) in columns.iter().enumerate() {
        let (expr, data_type) = pg_column(&column.typname, &column.ident)?;
        let part = aliased(&expr, &column.ident);
        if column.name == cursor {
            cursor_at = Some((index, part != column.part, column));
        }
        let mut field = Field::new(&column.name, data_type, true);
        if matches!(column.typname.as_str(), "json" | "jsonb") {
            let extension = ("ARROW:extension:name".to_string(), "arrow.json".to_string());
            field = field.with_metadata(std::collections::HashMap::from([extension]));
        }
        parts.push(part);
        fields.push(field);
    }
    let (index, own_form, column) = cursor_at?;
    let cursor = if own_form {
        // Compared as the row path renders it, so read that form from an extra column.
        let expr = (column.part.rsplit_once(" AS ")).map_or(column.part.as_str(), |(expr, _)| expr);
        parts.push(format!("{expr} AS {CURSOR_ALIAS}"));
        CursorField {
            index: columns.len(),
            width: None,
        }
    } else {
        let width = match column.typname.as_str() {
            "int2" => Some(2),
            "int4" => Some(4),
            "int8" => Some(8),
            _ => None,
        };
        CursorField { index, width }
    };
    Some(TypedRead {
        projection: parts.join(", "),
        cursor,
        block: ArrowBlock {
            schema: Arc::new(Schema::new(fields)),
            cursor_field: column.name.clone(),
        },
    })
}

/// One Arrow column being filled from binary values.
enum Column {
    Bool(BooleanBuilder),
    I16(Int16Builder),
    I32(Int32Builder),
    I64(Int64Builder),
    F32(Float32Builder),
    F64(Float64Builder),
    Text(StringBuilder),
    Binary(BinaryBuilder),
    Timestamp(TimestampMicrosecondBuilder, Option<Arc<str>>),
    Date(Date32Builder),
    Time(Time64MicrosecondBuilder),
}

impl Column {
    fn new(data_type: &DataType, rows: usize) -> Self {
        match data_type {
            DataType::Boolean => Self::Bool(BooleanBuilder::with_capacity(rows)),
            DataType::Int16 => Self::I16(Int16Builder::with_capacity(rows)),
            DataType::Int32 => Self::I32(Int32Builder::with_capacity(rows)),
            DataType::Int64 => Self::I64(Int64Builder::with_capacity(rows)),
            DataType::Float32 => Self::F32(Float32Builder::with_capacity(rows)),
            DataType::Float64 => Self::F64(Float64Builder::with_capacity(rows)),
            DataType::Binary => Self::Binary(BinaryBuilder::with_capacity(rows, rows * 16)),
            DataType::Timestamp(_, tz) => {
                Self::Timestamp(TimestampMicrosecondBuilder::with_capacity(rows), tz.clone())
            }
            DataType::Date32 => Self::Date(Date32Builder::with_capacity(rows)),
            DataType::Time64(_) => Self::Time(Time64MicrosecondBuilder::with_capacity(rows)),
            _ => Self::Text(StringBuilder::with_capacity(rows, rows * 16)),
        }
    }

    /// Appends one binary value; ±infinity keep Postgres' extremes.
    fn append(&mut self, value: Option<&[u8]>) -> anyhow::Result<()> {
        let Some(v) = value else {
            match self {
                Self::Bool(b) => b.append_null(),
                Self::I16(b) => b.append_null(),
                Self::I32(b) => b.append_null(),
                Self::I64(b) => b.append_null(),
                Self::F32(b) => b.append_null(),
                Self::F64(b) => b.append_null(),
                Self::Text(b) => b.append_null(),
                Self::Binary(b) => b.append_null(),
                Self::Timestamp(b, _) => b.append_null(),
                Self::Date(b) => b.append_null(),
                Self::Time(b) => b.append_null(),
            }
            return Ok(());
        };
        let offset_room = |used: usize| {
            if used + v.len() > i32::MAX as usize {
                anyhow::bail!("the block's values pass 2 GiB; lower the batch size")
            }
            Ok(())
        };
        match self {
            Self::Bool(b) => b.append_value(be::<1>(v)?[0] != 0),
            Self::I16(b) => b.append_value(i16::from_be_bytes(be(v)?)),
            Self::I32(b) => b.append_value(i32::from_be_bytes(be(v)?)),
            Self::I64(b) => b.append_value(i64::from_be_bytes(be(v)?)),
            Self::F32(b) => b.append_value(f32::from_be_bytes(be(v)?)),
            Self::F64(b) => b.append_value(f64::from_be_bytes(be(v)?)),
            Self::Text(b) => {
                offset_room(b.values_slice().len())?;
                b.append_value(std::str::from_utf8(v)?)
            }
            Self::Binary(b) => {
                offset_room(b.values_slice().len())?;
                b.append_value(v)
            }
            Self::Timestamp(b, _) => b.append_value(match i64::from_be_bytes(be(v)?) {
                micros @ (i64::MAX | i64::MIN) => micros,
                micros => micros
                    .checked_add(PG_EPOCH_MICROS)
                    .filter(|m| !matches!(*m, i64::MAX | i64::MIN))
                    .ok_or_else(|| anyhow::anyhow!("timestamp {micros} is out of Arrow's range"))?,
            }),
            Self::Date(b) => b.append_value(match i32::from_be_bytes(be(v)?) {
                days @ (i32::MAX | i32::MIN) => days,
                days => days
                    .checked_add(PG_EPOCH_DAYS)
                    .filter(|d| !matches!(*d, i32::MAX | i32::MIN))
                    .ok_or_else(|| anyhow::anyhow!("date {days} is out of Arrow's range"))?,
            }),
            Self::Time(b) => {
                let micros = i64::from_be_bytes(be(v)?);
                if !(0..86_400_000_000).contains(&micros) {
                    anyhow::bail!("time 24:00:00 has no Arrow Time64 value");
                }
                b.append_value(micros)
            }
        }
        Ok(())
    }

    fn finish(self) -> ArrayRef {
        match self {
            Self::Bool(mut b) => Arc::new(b.finish()),
            Self::I16(mut b) => Arc::new(b.finish()),
            Self::I32(mut b) => Arc::new(b.finish()),
            Self::I64(mut b) => Arc::new(b.finish()),
            Self::F32(mut b) => Arc::new(b.finish()),
            Self::F64(mut b) => Arc::new(b.finish()),
            Self::Text(mut b) => Arc::new(b.finish()),
            Self::Binary(mut b) => Arc::new(b.finish()),
            Self::Timestamp(mut b, tz) => Arc::new(b.finish().with_timezone_opt(tz)),
            Self::Date(mut b) => Arc::new(b.finish()),
            Self::Time(mut b) => Arc::new(b.finish()),
        }
    }
}

/// Builds one Arrow IPC block from binary tuples read with a [`TypedRead`] projection.
pub(super) struct ArrowBlock {
    schema: SchemaRef,
    /// The column of the block that holds the cursor.
    cursor_field: String,
}

impl ArrowBlock {
    pub(super) fn cursor_field(&self) -> &str {
        &self.cursor_field
    }

    pub(super) fn describe(&self) -> String {
        let fields = self.schema.fields().iter();
        let fields: Vec<_> = fields
            .map(|f| format!("{} {}", f.name(), f.data_type()))
            .collect();
        fields.join(", ")
    }

    pub(super) fn encode(&self, rows: &[Bytes]) -> anyhow::Result<CanonicalMessage> {
        let schema_fields = self.schema.fields();
        let mut columns: Vec<Column> = schema_fields
            .iter()
            .map(|field| Column::new(field.data_type(), rows.len()))
            .collect();
        for row in rows {
            // An extra cursor column after the block's own is left out.
            for ((column, value), field) in columns.iter_mut().zip(fields(row)).zip(schema_fields) {
                column
                    .append(value?)
                    .with_context(|| format!("column '{}'", field.name()))?;
            }
        }
        let columns = columns.into_iter().map(Column::finish).collect();
        let batch = arrow_array::RecordBatch::try_new(Arc::clone(&self.schema), columns)?;
        let mut writer = arrow_ipc::writer::StreamWriter::try_new(Vec::new(), &self.schema)?;
        writer.write(&batch)?;
        writer.finish()?;
        let mut message = CanonicalMessage::new(writer.into_inner()?, None);
        message.set_metadata(PACK_FORMAT_KEY, ARROW_STREAM);
        message.set_metadata(PACK_COUNT_KEY, rows.len().to_string());
        Ok(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoints::sqlx::copy::{copy_stream, copy_tuples};
    use crate::endpoints::sqlx::cursor::{ColumnRender, SqlCursor};

    fn column(name: &str, typname: &str, part: &str) -> ReadColumn {
        ReadColumn {
            name: name.into(),
            typname: typname.into(),
            ident: format!("\"{name}\""),
            part: part.into(),
            render: ColumnRender::Native,
        }
    }

    #[test]
    fn a_cursor_whose_typed_form_differs_is_read_from_an_extra_column() {
        let columns = [
            column("id", "int8", "\"id\""),
            column("ts", "timestamptz", "\"ts\"::text AS \"ts\""),
            column("amount", "numeric", "\"amount\"::text AS \"amount\""),
        ];
        let read = pg_typed_read(&columns, "id").unwrap();
        assert_eq!((read.cursor.index, read.cursor.width), (0, Some(8)));
        assert_eq!(
            read.projection,
            "\"id\", \"ts\", \"amount\"::text AS \"amount\""
        );

        let read = pg_typed_read(&columns, "ts").unwrap();
        assert_eq!((read.cursor.index, read.cursor.width), (3, None));
        assert!(read.projection.ends_with(", \"ts\"::text AS mqb_cursor"));
        assert_eq!(read.block.schema.fields().len(), 3);
    }

    #[test]
    fn binary_tuples_fill_the_block_and_name_the_cursor() {
        let columns = [
            column("id", "int4", "\"id\""),
            column("ts", "timestamptz", "\"ts\"::text AS \"ts\""),
            column("name", "text", "\"name\""),
        ];
        let read = pg_typed_read(&columns, "id").unwrap();
        let data = copy_stream(&[
            vec![
                Some(7i32.to_be_bytes().to_vec()),
                Some(0i64.to_be_bytes().to_vec()),
                Some(b"a".to_vec()),
            ],
            vec![
                Some(8i32.to_be_bytes().to_vec()),
                Some(i64::MAX.to_be_bytes().to_vec()),
                None,
            ],
        ]);
        let tuples = copy_tuples(&data).unwrap();
        assert_eq!(tuples.len(), 2);
        assert_eq!(read.cursor.read(&tuples[1]).unwrap(), SqlCursor::Int(8));

        let block = read.block.encode(&tuples).unwrap();
        let batch = arrow_ipc::reader::StreamReader::try_new(&block.payload[..], None)
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        use arrow_array::Array;
        use arrow_array::cast::AsArray;
        let ts = batch
            .column(1)
            .as_primitive::<arrow_array::types::TimestampMicrosecondType>();
        assert_eq!(ts.values(), &[PG_EPOCH_MICROS, i64::MAX]);
        assert!(batch.column(2).is_null(1));

        assert!(copy_tuples(&data.slice(..data.len() - 3)).is_err());
        assert!(copy_tuples(&Bytes::from_static(b"not copy")).is_err());
    }

    #[test]
    fn arrays_or_a_missing_cursor_column_stay_on_rows() {
        let id = column("id", "int8", "\"id\"");
        let tags = column("tags", "_text", "to_jsonb(\"tags\")::text AS \"tags\"");
        assert!(pg_typed_read(&[id, tags], "id").is_none());
        assert!(pg_typed_read(&[column("id", "int8", "\"id\"")], "other").is_none());
    }
}
